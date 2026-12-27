//! Derive's public option catalogue and per-expiry quotes.
use crate::public_data::{Instrument, SlimTicker};
use crate::venue::{Derive, Envelope, Pending, policy};
use safe_cex_engine::de::Number;
use safe_cex_engine::model::{
    DerivativeProduct, GreekConvention, Market, OptionChainQuery, OptionGreeks, ProductKind, Ticker,
};
use safe_cex_engine::option_chains::{
    self, ChainRow, OptionMarket, OptionTicker, TickerOption, implied_volatility,
};
use safe_cex_engine::request_context::{Context, Pacing, Policy, Scope};
use safe_cex_engine::{
    Cx, ErrorKind, Level, OptionCapabilities, OptionGreeksSource, OptionRfq, Outcome, Response,
    VenueError, log::code,
};
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};

const DEFAULT_UNIVERSE: u32 = 1;
const INSTRUMENT_NOT_FOUND: i64 = 12001;
const PAGE_SIZE: u32 = 1000;
pub(crate) const PUBLIC_PACING: Pacing = Pacing {
    group: 1,
    minimum_gap_ms: 250.,
};

pub(crate) const CAPABILITIES: OptionCapabilities = OptionCapabilities {
    chain: true,
    account_greeks: OptionGreeksSource::None,
    iv_orders: false,
    market_orders: false,
    trigger_orders: false,
    resting_reduce_only: false,
    native_amend: false,
    time_in_force: &[],
    rfq: OptionRfq::None,
};

fn read_policy() -> Policy {
    Policy {
        pacing: Some(PUBLIC_PACING),
        ..policy()
    }
}

#[derive(Debug, Deserialize)]
pub struct OptionDetails {
    pub index: String,
    pub expiry: u64,
    pub strike: Number,
    pub option_type: String,
    pub settlement_price: Option<Number>,
}

impl Instrument<'_> {
    pub(crate) fn project_option(&self) -> Option<(Market, DerivativeProduct)> {
        let details = self.option_details.as_ref()?;
        let universe = self.risk_universe_id?;
        if self.instrument_type != "option"
            || self.instrument_name.is_empty()
            || self.base_currency.is_empty()
            || self.quote_currency.is_empty()
            || details.index.is_empty()
            || details.expiry == 0
            || ![
                self.tick_size.0,
                self.amount_step.0,
                self.minimum_amount.0,
                details.strike.0,
            ]
            .into_iter()
            .all(|value| value.is_finite() && value > 0.)
        {
            return None;
        }
        let kind = match details.option_type.as_str() {
            "C" => ProductKind::Call,
            "P" => ProductKind::Put,
            _ => return None,
        };
        let mut market = self.common_market();
        market.symbol = market.id.clone();
        market.is_expiring = Some(true);
        market.is_perpetual = Some(false);
        market.is_read_only = Some(true);
        market.reduce_only_market = false;
        let chain = if universe == DEFAULT_UNIVERSE {
            format!("{}-USD", market.base)
        } else {
            format!("{}-USD@{universe}", market.base)
        };
        let terms = DerivativeProduct {
            market: 0,
            kind,
            underlying: market.base.clone(),
            expiry: Some(details.expiry.checked_mul(1000)? as f64),
            strike: Some(details.strike.0),
            settlement_asset: Some(market.quote.clone()),
            premium_asset: Some(market.quote.clone()),
            style: Some("european".into()),
            settlement: Some("cash".into()),
            chain: Some(chain),
            index: Some(details.index.clone()),
            settlement_price: finite(details.settlement_price),
        };
        Some((market, terms))
    }
}

#[derive(Debug, Deserialize)]
pub struct OptionPricing {
    #[serde(rename = "i")]
    mark_iv: Option<Number>,
    #[serde(rename = "bi")]
    bid_iv: Option<Number>,
    #[serde(rename = "ai")]
    ask_iv: Option<Number>,
    #[serde(rename = "f")]
    forward: Option<Number>,
    #[serde(rename = "d")]
    delta: Option<Number>,
    #[serde(rename = "g")]
    gamma: Option<Number>,
    #[serde(rename = "t")]
    theta: Option<Number>,
    #[serde(rename = "v")]
    vega: Option<Number>,
    #[serde(rename = "r")]
    rho: Option<Number>,
}

fn finite(value: Option<Number>) -> Option<f64> {
    value.map(|value| value.0).filter(|value| value.is_finite())
}

fn positive(value: Option<Number>) -> Option<f64> {
    finite(value).filter(|value| *value > 0.)
}

// Units measured against Derive's mainnet forward, vol and expiry. See DERIVE_RUST_PORT.md.
const GREEK_UNITS: &str = "Black-Scholes in USDC per underlying unit, using the venue forward: vega per vol point, theta per calendar day; rho as published (premium times years)";

impl OptionPricing {
    fn greeks(&self) -> Option<OptionGreeks> {
        let [delta, gamma, theta, vega, rho] =
            [self.delta, self.gamma, self.theta, self.vega, self.rho].map(finite);
        [delta, gamma, theta, vega, rho]
            .iter()
            .any(Option::is_some)
            .then(|| OptionGreeks {
                delta,
                gamma,
                theta,
                vega,
                rho,
                convention: GreekConvention::BsQuote,
                units: GREEK_UNITS.into(),
            })
    }
}

impl SlimTicker {
    pub(crate) fn option_quote(&self) -> TickerOption {
        let pricing = self.option_pricing.as_ref();
        let iv = |get: fn(&OptionPricing) -> Option<Number>| {
            finite(pricing.and_then(get)).and_then(implied_volatility)
        };
        TickerOption {
            mark_iv: iv(|p| p.mark_iv),
            bid_iv: positive(self.b).and_then(|_| iv(|p| p.bid_iv)),
            ask_iv: positive(self.a).and_then(|_| iv(|p| p.ask_iv)),
            bid_size: positive(self.b).and_then(|_| finite(self.bid_size)),
            ask_size: positive(self.a).and_then(|_| finite(self.ask_size)),
            underlying_price: positive(self.index),
            forward_price: positive(pricing.and_then(|p| p.forward)),
            greeks: pricing.and_then(OptionPricing::greeks),
            min_price: finite(self.minp),
            max_price: finite(self.maxp),
        }
    }

    pub(crate) fn apply_option_prices(&self, ticker: &mut Ticker) {
        self.apply_prices(ticker);
        ticker.bid = positive(self.b).unwrap_or_default();
        ticker.ask = positive(self.a).unwrap_or_default();
    }
}

#[derive(Deserialize)]
struct Catalogue<'a> {
    #[serde(borrow)]
    instruments: Vec<&'a serde_json::value::RawValue>,
    pagination: Pagination,
}

#[derive(Deserialize)]
struct Pagination {
    num_pages: u32,
}

#[derive(Deserialize)]
struct Quotes {
    tickers: HashMap<String, SlimTicker>,
}

#[derive(Default)]
pub(crate) struct OptionMarkets {
    pub(crate) requested: Vec<String>,
    pub(crate) universe: Option<u32>,
    loading: bool,
    loaded: bool,
    retry: safe_cex_engine::startup::Backoff<()>,
}

pub struct CatalogueRead {
    context: Context,
    /// Fixed for every page: a later account snapshot must not mix universes.
    universe: Option<u32>,
    page: u32,
    markets: Vec<Market>,
    products: HashMap<String, DerivativeProduct>,
}

pub struct ChainRead {
    root: Context,
    context: Context,
    query: OptionChainQuery,
    days: VecDeque<i64>,
    quotes: HashMap<String, SlimTicker>,
}

fn decode<'a, T: Deserialize<'a>>(response: Response<'a>) -> Result<Option<T>, VenueError> {
    if !(200..300).contains(&response.status) {
        return Err(VenueError::new(format!(
            "Derive option read: HTTP {}",
            response.status
        )));
    }
    let parsed = serde_json::from_str::<Envelope<T>>(response.body).map_err(|_| {
        VenueError::new("Malformed Derive option response").kind(ErrorKind::Internal)
    })?;
    if let Some(error) = parsed.error {
        if error.code == INSTRUMENT_NOT_FOUND {
            return Ok(None);
        }
        return Err(VenueError::new(format!(
            "Derive option read: {}",
            error.message
        )));
    }
    parsed
        .result
        .map(Some)
        .ok_or_else(|| VenueError::new("Derive option response had no result"))
}

impl Derive {
    pub(crate) fn load_option_catalogue(&mut self, cx: &mut Cx<'_, Pending>) {
        let state = &mut self.option_markets;
        if !self.options.enable_option_markets
            || state.loading
            || state.loaded
            || state.retry.waiting(&())
            || (!self.options.public_data_only && state.universe.is_none())
        {
            return;
        }
        state.loading = true;
        let universe = state.universe;
        self.option_catalogue_page(cx, universe, 1, Vec::new(), HashMap::new());
    }

    pub(crate) fn option_timer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        timer: safe_cex_engine::TimerId,
    ) -> bool {
        if self.option_markets.retry.on_timer(timer).is_none() {
            return false;
        }
        self.load_option_catalogue(cx);
        true
    }

    fn option_catalogue_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        universe: Option<u32>,
        page: u32,
        markets: Vec<Market>,
        products: HashMap<String, DerivativeProduct>,
    ) {
        let Ok(context) = cx.http_context(Scope::Background, read_policy()) else {
            self.option_catalogue_failed(cx, "Derive option catalogue context unavailable");
            return;
        };
        let mut body = serde_json::json!({
            "instrument_type": "option", "expired": false, "page": page, "page_size": PAGE_SIZE,
        });
        if let Some(universe) = universe {
            body["risk_universe_id"] = universe.into();
        }
        self.enqueue_read(
            cx,
            context.clone(),
            "get_all_instruments",
            body.to_string(),
            Pending::OptionCatalogue(Box::new(CatalogueRead {
                context,
                universe,
                page,
                markets,
                products,
            })),
            None,
        );
    }

    pub(crate) fn option_catalogue_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: CatalogueRead,
        response: Result<Response<'_>, &str>,
    ) {
        let live = cx.validate_http_context(&read.context).is_ok();
        let _ = cx.finish_http_context(&read.context);
        let result = match response {
            Ok(response) if live => decode::<Catalogue<'_>>(response),
            Ok(_) => {
                self.option_markets.loading = false;
                return;
            }
            Err(error) => Err(VenueError::new(error)),
        };
        let pages = match result {
            Ok(Some(result))
                if result.pagination.num_pages >= read.page
                    || (read.page == 1
                        && result.pagination.num_pages == 0
                        && result.instruments.is_empty()) =>
            {
                for raw in result.instruments {
                    let Ok(row) = serde_json::from_str::<Instrument<'_>>(raw.get()) else {
                        safe_cex_engine::startup::skipped_row(cx);
                        continue;
                    };
                    if read
                        .universe
                        .is_some_and(|id| row.risk_universe_id != Some(id))
                    {
                        continue;
                    }
                    if let Some((market, terms)) = row.project_option() {
                        if cx.store.market_by_id(&market.id).is_some()
                            || cx.store.market(&market.symbol).is_some()
                            || read.products.insert(market.symbol.clone(), terms).is_some()
                        {
                            self.option_catalogue_failed(cx, "Duplicate Derive option instrument");
                            return;
                        }
                        read.markets.push(market);
                    }
                }
                result.pagination.num_pages
            }
            Ok(None) if read.page == 1 => 0,
            Ok(_) => {
                self.option_catalogue_failed(cx, "Invalid Derive option catalogue pagination");
                return;
            }
            Err(error) => {
                self.option_catalogue_failed(cx, &error.message);
                return;
            }
        };
        if read.page < pages {
            self.option_catalogue_page(
                cx,
                read.universe,
                read.page + 1,
                read.markets,
                read.products,
            );
            return;
        }
        self.option_markets.loading = false;
        self.option_markets.loaded = true;
        self.option_markets.retry.succeeded(cx, &());
        if read.markets.is_empty() {
            if self.options.public_data_only {
                self.finish_public_startup(cx);
            }
            return;
        }
        read.markets
            .sort_unstable_by(|left, right| left.symbol.cmp(&right.symbol));
        let mut markets = cx.store.markets().to_vec();
        let products = read
            .markets
            .iter()
            .enumerate()
            .map(|(index, market)| {
                let mut product = read
                    .products
                    .remove(&market.symbol)
                    .expect("catalogued product");
                product.market = (markets.len() + index) as u32;
                product
            })
            .collect();
        markets.extend(read.markets);
        cx.store.set_markets(markets);
        cx.store.set_derivative_products(products);
        self.sync_option_interests(cx);
        if self.options.public_data_only {
            self.finish_public_startup(cx);
        }
    }

    fn option_catalogue_failed(&mut self, cx: &mut Cx<'_, Pending>, error: &str) {
        self.option_markets.loading = false;
        cx.notice(Level::Warn, code::REQUEST_FAILED, error);
        self.option_markets.retry.failed(cx, ());
        // Options are optional: a public session still gets its empty account state.
        if self.options.public_data_only {
            self.finish_public_startup(cx);
        }
    }

    pub(crate) fn fetch_option_chains(&self, cx: &mut Cx<'_, Pending>) {
        let Ok(context) = cx.admit_http_command(policy()) else {
            return;
        };
        let chains = option_chains::option_chains(
            cx.store.derivative_products().unwrap_or_default(),
            cx.store.markets(),
        );
        let _ = cx.done_context(
            &context,
            serde_json::to_string(&chains).expect("option chain summaries"),
        );
    }

    pub(crate) fn fetch_option_chain(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut query: OptionChainQuery,
    ) {
        let Ok(root) = cx.admit_caller_read_root(None, None) else {
            return;
        };
        if query.underlying.is_empty()
            || [query.expiry, query.strike_min, query.strike_max]
                .into_iter()
                .flatten()
                .any(|value| !value.is_finite() || value < 0.)
            || matches!((query.strike_min, query.strike_max), (Some(min), Some(max)) if min > max)
        {
            let _ = cx.fail_context(
                &root,
                VenueError::new("Invalid Derive option chain query")
                    .kind(ErrorKind::InvalidInput)
                    .outcome(Outcome::NotSent),
            );
            return;
        }
        if let Err(error) = option_chains::resolve_chain(
            cx.store.derivative_products(),
            cx.store.markets(),
            &mut query,
        ) {
            let _ = cx.fail_context(&root, error);
            return;
        }
        let mut days: Vec<_> = chain_products(cx.store, &query)
            .filter_map(|(product, _)| product.expiry)
            .map(|expiry| (expiry as i64).div_euclid(safe_cex_engine::time::DAY_MS))
            .collect();
        days.sort_unstable();
        days.dedup();
        self.option_chain_page(cx, root, query, days.into(), HashMap::new());
    }

    fn option_chain_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        root: Context,
        query: OptionChainQuery,
        mut days: VecDeque<i64>,
        quotes: HashMap<String, SlimTicker>,
    ) {
        let Some(day) = days.pop_front() else {
            let mut rows: Vec<_> = chain_products(cx.store, &query)
                .filter_map(|(product, market)| {
                    let row = quotes.get(&market.id)?;
                    let mut ticker = Ticker {
                        id: market.id.clone(),
                        symbol: market.symbol.clone(),
                        ..Ticker::default()
                    };
                    row.apply_option_prices(&mut ticker);
                    Some(ChainRow {
                        market: OptionMarket {
                            market,
                            option: option_chains::terms(product, market)?,
                        },
                        ticker: OptionTicker {
                            ticker,
                            option: row.option_quote(),
                        },
                    })
                })
                .collect();
            option_chains::sort_rows(&mut rows);
            let result = serde_json::to_string(&rows).expect("option chain rows");
            let _ = cx.done_context(&root, result);
            return;
        };
        let Ok(context) = cx.http_leg_context(&root, read_policy()) else {
            let _ = cx.fail_context(&root, "Derive option quote context unavailable");
            return;
        };
        let (year, month, date) = safe_cex_engine::time::civil_from_days(day);
        let body = serde_json::json!({
            "instrument_type": "option", "currency": query.underlying,
            "expiry_date": format!("{year:04}{month:02}{date:02}"),
        });
        self.enqueue_read(
            cx,
            context.clone(),
            "get_tickers",
            body.to_string(),
            Pending::OptionChain(Box::new(ChainRead {
                root,
                context,
                query,
                days,
                quotes,
            })),
            None,
        );
    }

    pub(crate) fn option_chain_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: ChainRead,
        response: Result<Response<'_>, &str>,
    ) {
        let live = cx
            .validate_read_http_delivery(&read.root, &read.context)
            .is_ok();
        let _ = cx.finish_http_context(&read.context);
        let result = match response {
            Ok(response) if live => decode::<Quotes>(response),
            Ok(_) => return,
            Err(error) => Err(VenueError::new(error)),
        };
        match result {
            Ok(quotes) => {
                if let Some(quotes) = quotes {
                    read.quotes.extend(quotes.tickers);
                }
                self.option_chain_page(cx, read.root, read.query, read.days, read.quotes);
            }
            Err(error) => {
                let _ = cx.fail_context(&read.root, error);
            }
        }
    }
}

fn chain_products<'a>(
    store: &'a safe_cex_engine::Store,
    query: &'a OptionChainQuery,
) -> impl Iterator<Item = (&'a DerivativeProduct, &'a Market)> {
    store
        .derivative_products()
        .unwrap_or_default()
        .iter()
        .filter_map(|product| {
            let market = store.markets().get(product.market as usize)?;
            (market.active && option_chains::matches(product, query)).then_some((product, market))
        })
}
