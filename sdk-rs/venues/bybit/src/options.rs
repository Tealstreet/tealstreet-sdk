//! Native option terms, quote queries and account Greeks.
use crate::policy::{entry_policy, read_policy};
use crate::sign::{self, Query};
use crate::trading::codes::BYBIT;
use crate::wire::*;
use crate::{BybitLinear, Category, MARKETS_PATH, Pending, Rest, Then, venue_error};
use safe_cex_engine::classify::{self, Native, NativeCode, ReadRetry, Released};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::model::{GreekConvention, OptionChainQuery, OptionGreeks, Ticker};
use safe_cex_engine::option_chains::{
    self, ChainRow, OptionMarket, OptionTicker, TickerOption, implied_volatility,
};
use safe_cex_engine::request_context::{
    Context, Credential, Operation, Policy, RetryEvidence, RetryPolicy,
};
use safe_cex_engine::{CredentialSlot, Cx, ErrorKind, Method, Outcome, Response, VenueError};
use serde::{Deserialize, Serialize};

type Opt<'a> = Option<Str<'a>>;

/// `bsQuote`, measured 2026-12-09 on 652 live BTC rows of `/v5/market/tickers?category=option`
/// against Black-Scholes at `markIv`, `underlyingPrice`, zero rates and the listed
/// `deliveryTime`: median relative error 0.00% delta, 0.03% gamma, 0.01% vega per vol
/// point, 0.02% theta per calendar day, all in the USDT premium.
pub(crate) const GREEK_UNITS: &str = "Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day";
/// Position and coin totals are not the per-unit ticker figures; nothing has measured them.
pub(crate) const POSITION_UNITS: &str =
    "As /v5/position/list reports them for the whole position; scale not measured";
const ACCOUNT_UNITS: &str = "As /v5/asset/coin-greeks reports them; scale not measured";

/// Bybit option orders, from `POST /v5/order/create` and `/v5/order/amend`
/// (bybit-exchange.github.io/docs/v5/order/create-order): `orderType` Market or
/// Limit; `timeInForce` GTC, IOC, FOK or PostOnly (verified live on mainnet
/// 2026-12-09: a resting option PostOnly reports `PostOnly` back, a crossing one
/// cancels with `EC_PostOnlyWillTakeLiquidity`); `orderIv` is option only; `triggerPrice`
/// is linear and inverse only, and option orders carry only full-size market
/// TP/SL, which this SDK does not send; `reduceOnly` is valid for option with no
/// time-in-force condition. Amends
/// go through `/v5/order/amend`; greeks come from `/v5/asset/coin-greeks`.
pub(crate) const OPTION_CAPABILITIES: safe_cex_engine::OptionCapabilities =
    safe_cex_engine::OptionCapabilities {
        chain: true,
        account_greeks: safe_cex_engine::OptionGreeksSource::Venue,
        iv_orders: true,
        market_orders: true,
        trigger_orders: false,
        resting_reduce_only: true,
        native_amend: true,
        time_in_force: &safe_cex_engine::OptionCapabilities::EVERY_TIME_IN_FORCE,
        rfq: safe_cex_engine::OptionRfq::None,
    };

/// One option query in flight under its command's Read Context.
pub enum Request {
    Chain {
        context: Context,
        query: OptionChainQuery,
        quotes: Vec<OptionTicker>,
        invalid: bool,
    },
    Greeks {
        context: Context,
        rows: Vec<AccountGreeks>,
        invalid: bool,
        resent: bool,
    },
}

impl Request {
    pub(crate) fn context(&self) -> &Context {
        match self {
            Request::Chain { context, .. } | Request::Greeks { context, .. } => context,
        }
    }
}

fn refused(message: &str, kind: ErrorKind) -> VenueError {
    VenueError::new(message)
        .kind(kind)
        .outcome(Outcome::NotSent)
}

fn malformed() -> VenueError {
    VenueError::new("Malformed Bybit option response").kind(ErrorKind::Internal)
}

#[derive(Serialize)]
pub struct AccountGreeks {
    underlying: String,
    #[serde(flatten)]
    greeks: OptionGreeks,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CoinGreeks<'a> {
    #[serde(borrow)]
    base_coin: Str<'a>,
    #[serde(borrow, default)]
    total_delta: Opt<'a>,
    #[serde(borrow, default)]
    total_gamma: Opt<'a>,
    #[serde(borrow, default)]
    total_vega: Opt<'a>,
    #[serde(borrow, default)]
    total_theta: Opt<'a>,
}

/// A published finite decimal; absent or empty is unknown, never zero.
fn known(value: &Opt<'_>) -> Option<f64> {
    present(value).map(float).filter(|value| value.is_finite())
}

/// Bybit publishes no rho; `None` when it published no greek at all.
pub(crate) fn greeks(
    [delta, gamma, vega, theta]: [&Opt<'_>; 4],
    convention: GreekConvention,
    units: &str,
) -> Option<OptionGreeks> {
    let greeks = OptionGreeks {
        delta: known(delta),
        gamma: known(gamma),
        vega: known(vega),
        theta: known(theta),
        rho: None,
        convention,
        units: units.into(),
    };
    [greeks.delta, greeks.gamma, greeks.vega, greeks.theta]
        .iter()
        .any(Option::is_some)
        .then_some(greeks)
}

/// A chain row's ticker. Bybit publishes no forward price and no matchable price
/// band on its tickers, so those stay unknown.
fn option_ticker(row: &TickerRow<'_>) -> OptionTicker {
    OptionTicker {
        ticker: Ticker {
            id: row.symbol.to_string(),
            symbol: row.symbol.to_string(),
            bid: or_zero(&row.bid1_price),
            ask: or_zero(&row.ask1_price),
            last: or_zero(&row.last_price),
            mark: or_zero(&row.mark_price),
            index: or_zero(&row.index_price),
            percentage: or_zero(&row.change24h) * 100.0,
            open_interest: or_zero(&row.open_interest),
            volume: or_zero(&row.volume24h),
            quote_volume: or_zero(&row.turnover24h),
            ..Ticker::default()
        },
        option: TickerOption {
            mark_iv: known(&row.mark_iv).and_then(implied_volatility),
            bid_iv: known(&row.bid1_iv).and_then(implied_volatility),
            ask_iv: known(&row.ask1_iv).and_then(implied_volatility),
            bid_size: known(&row.bid1_size),
            ask_size: known(&row.ask1_size),
            underlying_price: known(&row.underlying_price).filter(|price| *price > 0.0),
            forward_price: None,
            greeks: greeks(
                [&row.delta, &row.gamma, &row.vega, &row.theta],
                GreekConvention::BsQuote,
                GREEK_UNITS,
            ),
            min_price: None,
            max_price: None,
        },
    }
}

pub(crate) fn on_item(request: &mut Request, item: &str) {
    match request {
        Request::Chain {
            quotes, invalid, ..
        } => {
            if let Ok(row) = serde_json::from_str::<TickerRow>(item) {
                if row.symbol.is_empty()
                    || [
                        &row.bid1_price,
                        &row.ask1_price,
                        &row.bid1_size,
                        &row.ask1_size,
                        &row.last_price,
                        &row.index_price,
                        &row.change24h,
                        &row.open_interest,
                        &row.volume24h,
                        &row.turnover24h,
                        &row.mark_price,
                        &row.mark_iv,
                        &row.bid1_iv,
                        &row.ask1_iv,
                        &row.underlying_price,
                        &row.delta,
                        &row.gamma,
                        &row.vega,
                        &row.theta,
                    ]
                    .into_iter()
                    .any(|value| present(value).is_some_and(|value| !float(value).is_finite()))
                {
                    *invalid = true;
                    return;
                }
                quotes.push(option_ticker(&row));
            } else {
                *invalid = true;
            }
        }
        Request::Greeks { rows, invalid, .. } => {
            if let Ok(row) = serde_json::from_str::<CoinGreeks>(item) {
                if row.base_coin.is_empty()
                    || [
                        &row.total_delta,
                        &row.total_gamma,
                        &row.total_vega,
                        &row.total_theta,
                    ]
                    .iter()
                    .any(|value| !float_of(value).is_finite())
                {
                    *invalid = true;
                    return;
                }
                rows.push(AccountGreeks {
                    underlying: row.base_coin.into_owned(),
                    greeks: OptionGreeks {
                        delta: known(&row.total_delta),
                        gamma: known(&row.total_gamma),
                        vega: known(&row.total_vega),
                        theta: known(&row.total_theta),
                        rho: None,
                        convention: GreekConvention::Unmeasured,
                        units: ACCOUNT_UNITS.into(),
                    },
                });
            } else {
                *invalid = true;
            }
        }
    }
}

impl BybitLinear {
    /// A product the account has not enabled is its configuration.
    fn options_enabled(&self, cx: &mut Cx<'_, Pending>, context: &Context) -> bool {
        if self.category_enabled(Category::Option) {
            return true;
        }
        let refusal = refused(
            "Options are not enabled on this Bybit account",
            ErrorKind::InvalidInput,
        );
        let _ = cx.fail_context(context, refusal);
        false
    }

    pub(crate) fn fetch_option_chain(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut query: OptionChainQuery,
    ) {
        // The engine owns an initial admission refusal.
        let Ok(context) = cx.admit_http_command(read_policy()) else {
            return;
        };
        if !self.options_enabled(cx, &context) {
            return;
        }
        self.refresh_stale_options(cx);
        if query.underlying.is_empty()
            || [query.expiry, query.strike_min, query.strike_max]
                .into_iter()
                .flatten()
                .any(|value| !value.is_finite() || value < 0.0)
            || matches!((query.strike_min, query.strike_max), (Some(min), Some(max)) if min > max)
        {
            let refusal = refused("Invalid Bybit option chain query", ErrorKind::InvalidInput);
            let _ = cx.fail_context(&context, refusal);
            return;
        }
        if let Err(refusal) = option_chains::resolve_chain(
            cx.store.derivative_products(),
            cx.store.markets(),
            &mut query,
        ) {
            let _ = cx.fail_context(&context, refusal);
            return;
        }
        self.select_category(Category::Option);
        let params = Query::new()
            .str("category", "option")
            .str("baseCoin", &query.underlying);
        let rest = Rest::get("/v5/market/tickers", params).streamed();
        let url = format!("{}{}?{}", self.paths.rest, rest.path, rest.payload);
        let pending = Pending {
            category: self.category,
            rest,
            then: Then::Options(Request::Chain {
                context: context.clone(),
                query,
                quotes: Vec::new(),
                invalid: false,
            }),
            read: None,
        };
        match cx.request_managed_with_headers(
            context.clone(),
            None,
            Method::Get,
            url,
            self.public_headers(),
            None,
            pending,
        ) {
            Ok(request) => cx.stream_response(request, ArrayAt::Path(MARKETS_PATH)),
            Err((_, error)) => {
                let _ = cx.fail_context(&context, error.venue_error());
            }
        }
    }

    /// Answered from the catalogue under the command's own authority.
    pub(crate) fn fetch_option_chains(&self, cx: &mut Cx<'_, Pending>) {
        let Ok(context) = cx.admit_http_command(entry_policy(Operation::Read)) else {
            return;
        };
        if !self.options_enabled(cx, &context) {
            return;
        }
        let chains = option_chains::option_chains(
            cx.store.derivative_products().unwrap_or_default(),
            cx.store.markets(),
        );
        let _ = cx.done_context(&context, serde_json::to_string(&chains).unwrap_or_default());
    }

    /// The GET credential: the read key when configured, else the primary.
    /// Like trading, Greeks need the account's primary key at all.
    pub(crate) fn greeks_credentials(&self) -> Option<(CredentialSlot, sign::Credentials)> {
        self.select_key(crate::KeyUse::AccountRead)
            .map(|(selection, identity)| (selection.slot(), identity.clone()))
    }

    pub(crate) fn fetch_account_greeks(&mut self, cx: &mut Cx<'_, Pending>) {
        let identity = self.greeks_credentials();
        // A read may be repeated once after a native signature refusal.
        let policy = Policy {
            operation: Operation::Read,
            credential: identity.as_ref().map(|(slot, identity)| Credential {
                slot: *slot,
                reference: identity.credential.clone(),
            }),
            timeout_ms: read_policy().timeout_ms,
            pacing: None,
            retry: RetryPolicy::ReadFailure,
        };
        let Ok(context) = cx.admit_http_command(policy) else {
            return;
        };
        if !self.options_enabled(cx, &context) {
            return;
        }
        if identity.is_none() {
            let refusal = refused(
                "Bybit account Greeks need an API key",
                ErrorKind::AuthInvalid,
            );
            let _ = cx.fail_context(&context, refusal);
            return;
        }
        self.select_category(Category::Option);
        self.send_greeks(cx, context, false);
    }

    fn send_greeks(&mut self, cx: &mut Cx<'_, Pending>, context: Context, resent: bool) {
        let Some((_, credentials)) = self.greeks_credentials() else {
            let _ = cx.fail_context(
                &context,
                refused(
                    "Bybit account Greeks need an API key",
                    ErrorKind::AuthInvalid,
                ),
            );
            return;
        };
        let rest = Rest::get("/v5/asset/coin-greeks", Query::new())
            .streamed()
            .signed();
        let url = format!("{}{}", self.paths.rest, rest.path);
        let signing = self.http_signer(credentials, rest.payload.clone());
        let pending = Pending {
            category: self.category,
            rest,
            then: Then::Options(Request::Greeks {
                context: context.clone(),
                rows: Vec::new(),
                invalid: false,
                resent,
            }),
            read: None,
        };
        match cx.request_signed_managed(
            context.clone(),
            None,
            Method::Get,
            url,
            None,
            Box::new(signing),
            pending,
        ) {
            Ok(request) => cx.stream_response(request, ArrayAt::Path(MARKETS_PATH)),
            Err((_, error)) => {
                let _ = cx.fail_context(&context, error.venue_error());
            }
        }
    }

    /// A delivered answer, or the engine's typed failure for this read.
    pub(crate) fn on_options_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Request,
        response: Result<Response<'_>, VenueError>,
    ) {
        let context = read.context().clone();
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let _ = cx.fail_context(&context, error);
                return;
            }
        };
        // Only this exact live delivery may answer the command.
        if cx.validate_read_http_delivery(&context, &context).is_err() {
            return;
        }
        let invalid = match &read {
            Request::Chain { invalid, .. } | Request::Greeks { invalid, .. } => *invalid,
        };
        if invalid {
            let _ = cx.fail_context(&context, malformed());
            return;
        }
        if let Some((code, message)) = venue_error(&response) {
            // Bybit's own clock is evidence; read it before sanitizing.
            let server = crate::trading::ordinary::server_time(&message);
            let message = crate::signing_rejection(code, &message).unwrap_or(message);
            let native_code = serde_json::from_str::<Status>(response.body)
                .ok()
                .and_then(|status| status.ret_code)
                .is_some()
                .then_some(code);
            let native = native_code.map(|code| Native {
                code: NativeCode::Int(code),
                message: &message,
            });
            let failure = classify::read(
                &BYBIT,
                Released::Response(&response),
                native.as_ref(),
                format!("Bybit options: {message}"),
            );
            if failure.retry == Some(ReadRetry::NativeResend)
                && matches!(read, Request::Greeks { resent: false, .. })
                && let Ok(retry) = cx.http_retry_context(&context, RetryEvidence::ReadFailure)
            {
                if let Some(server) = server {
                    cx.observe_protocol_time(server);
                }
                self.send_greeks(cx, retry, true);
                return;
            }
            let _ = cx.fail_context(&context, failure.error);
            return;
        }
        if !crate::account::valid_snapshot_list(response.body, "", None) {
            let _ = cx.fail_context(&context, malformed());
            return;
        }
        let result = match read {
            Request::Greeks { rows, .. } => serde_json::to_string(&rows),
            Request::Chain { query, quotes, .. } => {
                let mut rows: Vec<_> = cx
                    .store
                    .derivative_products()
                    .into_iter()
                    .flatten()
                    .filter(|row| option_chains::matches(row, &query))
                    .filter_map(|product| {
                        let market = cx.store.markets().get(product.market as usize)?;
                        if !market.active {
                            return None;
                        }
                        let ticker = quotes
                            .iter()
                            .find(|quote| quote.ticker.symbol == market.symbol)?;
                        Some(ChainRow {
                            market: OptionMarket {
                                market,
                                option: option_chains::terms(product, market)?,
                            },
                            ticker,
                        })
                    })
                    .collect();
                option_chains::sort_rows(&mut rows);
                serde_json::to_string(&rows)
            }
        };
        let _ = match result {
            Ok(data) => cx.done_context(&context, data),
            Err(error) => cx.fail_context(
                &context,
                VenueError::new(error.to_string()).kind(ErrorKind::Internal),
            ),
        };
    }
}
