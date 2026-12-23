//! Caller-owned option chain observations and account Greeks.
use crate::{BinanceFutures, Pending, Query, reads};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::model::{GreekConvention, OptionChainQuery, OptionGreeks};
use safe_cex_engine::option_chains::{
    self, ChainRow, OptionMarket, OptionTicker, TickerOption, implied_volatility,
};
use safe_cex_engine::request_context::Context;
use safe_cex_engine::{Command, Cx, ErrorKind, Response, VenueError};
use serde::{Deserialize, Serialize};

/// `bsQuote`, measured 2026-12-09 on 658 live BTC rows of `/eapi/v1/mark` against
/// Black-Scholes at `markIV`, the ticker's `exercisePrice`, `riskFreeInterest` and the
/// listed `expiryDate`: delta and vega per vol point match to a median 0.00%; gamma
/// (per one USDT move) to 1.4%, and theta to the rate-free decay per calendar day to
/// 1.4%, both in USDT. Same scale, so one convention.
const GREEK_UNITS: &str = "Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day";
const ACCOUNT_UNITS: &str = "As /eapi/v1/marginAccount reports them; scale not measured";
pub struct Request {
    root: Context,
    leg: Context,
    stage: Stage,
}
enum Stage {
    Tickers(OptionChainQuery),
    Marks(OptionChainQuery, Vec<Ticker>),
    Greeks,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ticker {
    symbol: String,
    bid_price: String,
    ask_price: String,
    exercise_price: String,
    #[serde(default)]
    last_price: Option<String>,
    #[serde(default)]
    price_change_percent: Option<String>,
    #[serde(default)]
    volume: Option<String>,
    #[serde(default)]
    amount: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mark {
    symbol: String,
    mark_price: String,
    #[serde(rename = "markIV")]
    mark_iv: String,
    #[serde(rename = "bidIV")]
    bid_iv: String,
    #[serde(rename = "askIV")]
    ask_iv: String,
    delta: Option<String>,
    gamma: Option<String>,
    vega: Option<String>,
    theta: Option<String>,
    /// The highest price a buy may rest at and the lowest a sell may: "Current
    /// highest buy price" and "Current lowest sell price" in the `/eapi/v1/mark` docs.
    #[serde(default)]
    high_price_limit: Option<String>,
    #[serde(default)]
    low_price_limit: Option<String>,
}
#[derive(Deserialize)]
struct Account {
    greek: Vec<Greek>,
}
#[derive(Deserialize)]
struct Greek {
    underlying: String,
    delta: String,
    gamma: String,
    vega: String,
    theta: String,
}
#[derive(Serialize)]
struct AccountGreeks {
    underlying: String,
    #[serde(flatten)]
    greeks: OptionGreeks,
}
fn error(message: &str) -> VenueError {
    VenueError::new(message).kind(ErrorKind::InvalidInput)
}
fn number(value: &str) -> Result<f64, VenueError> {
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| error("Malformed option quote or Greeks"))
}
fn optional(value: &Option<String>) -> Result<Option<f64>, VenueError> {
    value
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(number)
        .transpose()
}
fn encode(value: &impl Serialize) -> Result<String, VenueError> {
    serde_json::to_string(value).map_err(|_| error("Option result encoding failed"))
}

impl BinanceFutures {
    pub(crate) fn options_product_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: Command,
    ) -> Result<(), Command> {
        match command {
            Command::FetchOptionChains { .. } => {
                let Ok(root) = Self::read_context(cx, None) else {
                    return Ok(());
                };
                let chains = option_chains::option_chains(
                    cx.store.derivative_products().unwrap_or_default(),
                    cx.store.markets(),
                );
                match encode(&chains) {
                    Ok(result) => {
                        let _ = cx.done_context(&root, result);
                    }
                    Err(error) => {
                        let _ = cx.fail_context(&root, error);
                    }
                }
            }
            Command::FetchOptionChain { mut query, .. } => {
                let Ok(root) = Self::read_context(cx, None) else {
                    return Ok(());
                };
                if query.underlying.is_empty()
                    || [query.expiry, query.strike_min, query.strike_max]
                        .into_iter()
                        .flatten()
                        .any(|v| !v.is_finite() || v < 0.)
                    || matches!((query.strike_min,query.strike_max),(Some(a),Some(b)) if a>b)
                {
                    let _ = cx.fail_context(&root, error("Invalid option chain query"));
                    return Ok(());
                }
                if let Err(refusal) = option_chains::resolve_chain(
                    cx.store.derivative_products(),
                    cx.store.markets(),
                    &mut query,
                ) {
                    let _ = cx.fail_context(&root, refusal);
                    return Ok(());
                }
                self.issue_option_product(cx, root, Stage::Tickers(query));
            }
            Command::FetchAccountGreeks { .. } => {
                if !self.credentials.has_primary() {
                    cx.refuse_command(
                        safe_cex_engine::request_context::Operation::Read,
                        error("Binance Options private credentials are required"),
                    );
                    return Ok(());
                }
                let Ok((selection, id)) = self
                    .credentials
                    .select(CredentialRole::Read { scope: None })
                else {
                    return Ok(());
                };
                let Ok(root) =
                    Self::read_context(cx, Some(selection.credential(id.credential.clone())))
                else {
                    return Ok(());
                };
                self.issue_option_product(cx, root, Stage::Greeks);
            }
            command => return Err(command),
        }
        Ok(())
    }
    fn issue_option_product(&mut self, cx: &mut Cx<'_, Pending>, root: Context, stage: Stage) {
        let selected = if matches!(stage, Stage::Greeks) {
            self.credentials
                .select(CredentialRole::Read { scope: None })
                .ok()
                .map(|(selection, id)| (selection.credential(id.credential.clone()), id.clone()))
        } else {
            None
        };
        let credential = selected.as_ref().map(|(c, _)| c.clone());
        let leg = match cx.http_leg_context(&root, reads::policy(credential)) {
            Ok(leg) => leg,
            Err(e) => {
                let _ = cx.fail_context(&root, e.venue_error());
                return;
            }
        };
        let path = match &stage {
            Stage::Tickers(_) => self.paths.daily,
            Stage::Marks(..) => self.paths.premium_index,
            Stage::Greeks => self.paths.balance,
        };
        self.managed_read(
            cx,
            leg.clone(),
            reads::Read {
                url: format!("{}{path}", self.urls.rest),
                credentials: selected.map(|(_, id)| id),
                query: Query::new(),
                stream: None,
            },
            Pending::OptionsProduct(Box::new(Request { root, leg, stage })),
        );
    }
    pub(crate) fn options_product_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        let _ = cx.finish_http_context(&request.leg);
        let _ = cx.fail_context(&request.root, error);
    }
    pub(crate) fn options_product_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if cx
            .validate_read_http_delivery(&request.root, &request.leg)
            .is_err()
        {
            let _ = cx.finish_http_context(&request.leg);
            return;
        }
        if let Some((_, message)) = crate::account::venue_error(&response) {
            self.options_product_failed(cx, request, error(&message));
            return;
        }
        let result: Result<Option<String>, VenueError> = match &request.stage {
            Stage::Tickers(_) => serde_json::from_str::<Vec<Ticker>>(response.body)
                .map(|_| None)
                .map_err(|_| error("Malformed option ticker response")),
            Stage::Marks(query, tickers) => self
                .option_chain_json(cx, query, tickers, response.body)
                .map(Some),
            Stage::Greeks => serde_json::from_str::<Account>(response.body)
                .map_err(|_| error("Malformed account Greeks"))
                .and_then(|account| {
                    let rows = account
                        .greek
                        .into_iter()
                        .map(|g| {
                            let underlying = cx
                                .store
                                .derivative_products()
                                .into_iter()
                                .flatten()
                                .find(|p| format!("{}USDT", p.underlying) == g.underlying)
                                .map_or(g.underlying.clone(), |p| p.underlying.clone());
                            Ok(AccountGreeks {
                                underlying,
                                greeks: OptionGreeks {
                                    delta: Some(number(&g.delta)?),
                                    gamma: Some(number(&g.gamma)?),
                                    vega: Some(number(&g.vega)?),
                                    theta: Some(number(&g.theta)?),
                                    rho: None,
                                    convention: GreekConvention::Unmeasured,
                                    units: ACCOUNT_UNITS.into(),
                                },
                            })
                        })
                        .collect::<Result<Vec<_>, VenueError>>()?;
                    encode(&rows).map(Some)
                }),
        };
        let _ = cx.finish_http_context(&request.leg);
        match result {
            Err(error) => {
                let _ = cx.fail_context(&request.root, error);
            }
            Ok(Some(result)) => {
                let _ = cx.done_context(&request.root, result);
            }
            Ok(None) => {
                if let Stage::Tickers(query) = request.stage {
                    let tickers =
                        serde_json::from_str(response.body).expect("validated ticker response");
                    self.issue_option_product(cx, request.root, Stage::Marks(query, tickers));
                }
            }
        }
    }
    fn option_chain_json(
        &self,
        cx: &Cx<'_, Pending>,
        query: &OptionChainQuery,
        tickers: &[Ticker],
        body: &str,
    ) -> Result<String, VenueError> {
        let marks: Vec<Mark> =
            serde_json::from_str(body).map_err(|_| error("Malformed option marks"))?;
        let mut rows = Vec::new();
        for product in cx.store.derivative_products().into_iter().flatten() {
            if !option_chains::matches(product, query) {
                continue;
            }
            let Some(market) = cx.store.markets().get(product.market as usize) else {
                return Err(error("Option catalogue changed"));
            };
            let Some(mark) = marks.iter().find(|m| m.symbol == market.symbol) else {
                continue;
            };
            let ticker = tickers.iter().find(|t| t.symbol == market.symbol);
            let greeks = match (&mark.delta, &mark.gamma, &mark.vega, &mark.theta) {
                (None, None, None, None) => None,
                // Binance publishes no rho.
                (Some(d), Some(g), Some(v), Some(t)) => Some(OptionGreeks {
                    delta: Some(number(d)?),
                    gamma: Some(number(g)?),
                    vega: Some(number(v)?),
                    theta: Some(number(t)?),
                    rho: None,
                    convention: GreekConvention::BsQuote,
                    units: GREEK_UNITS.into(),
                }),
                _ => return Err(error("Incomplete option Greeks")),
            };
            let price = |field: fn(&Ticker) -> &str| {
                ticker
                    .map(|t| number(field(t)))
                    .transpose()
                    .map(|v| v.unwrap_or(0.))
            };
            let optional_field = |field: fn(&Ticker) -> &Option<String>| {
                ticker
                    .map(|t| optional(field(t)))
                    .transpose()
                    .map(|v| v.flatten())
            };
            let underlying = price(|t| &t.exercise_price)?;
            // Binance's ticker carries no touch sizes and it publishes no forward.
            let row = OptionTicker {
                ticker: safe_cex_engine::model::Ticker {
                    id: market.symbol.clone(),
                    symbol: market.symbol.clone(),
                    bid: price(|t| &t.bid_price)?,
                    ask: price(|t| &t.ask_price)?,
                    last: optional_field(|t| &t.last_price)?.unwrap_or(0.),
                    mark: number(&mark.mark_price)?,
                    index: underlying,
                    percentage: optional_field(|t| &t.price_change_percent)?.unwrap_or(0.) * 100.,
                    volume: optional_field(|t| &t.volume)?.unwrap_or(0.),
                    quote_volume: optional_field(|t| &t.amount)?.unwrap_or(0.),
                    ..Default::default()
                },
                option: TickerOption {
                    // Binance sends -1 for an IV it cannot quote.
                    mark_iv: implied_volatility(number(&mark.mark_iv)?),
                    bid_iv: implied_volatility(number(&mark.bid_iv)?),
                    ask_iv: implied_volatility(number(&mark.ask_iv)?),
                    bid_size: None,
                    ask_size: None,
                    underlying_price: (underlying > 0.).then_some(underlying),
                    forward_price: None,
                    greeks,
                    min_price: optional(&mark.low_price_limit)?,
                    max_price: optional(&mark.high_price_limit)?,
                },
            };
            rows.push(ChainRow {
                market: OptionMarket {
                    market,
                    option: option_chains::terms(product, market)
                        .ok_or_else(|| error("Incomplete option terms"))?,
                },
                ticker: row,
            });
        }
        option_chains::sort_rows(&mut rows);
        encode(&rows)
    }
}
