//! Option chains read from the catalogue: the chain listing, query resolution and
//! the option terms a chain row carries. Shared by every venue that lists options.
use crate::model::{
    DerivativeProduct, Market, OptionChainQuery, OptionGreeks, OptionRight, ProductKind, Ticker,
};
use crate::{ErrorKind, Outcome, VenueError};
use serde::Serialize;

/// One chain and its listed expiries, as `fetchOptionChains` answers it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChainSummary {
    pub chain: String,
    pub underlying: String,
    pub index: String,
    pub premium_asset: String,
    pub settle_asset: String,
    pub expiries: Vec<f64>,
}

/// An option market's terms on the wire, as `Market.option` declares them.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionTerms<'a> {
    pub underlying: &'a str,
    pub expiry: f64,
    pub strike: f64,
    pub right: &'static str,
    pub style: &'static str,
    pub settlement: &'static str,
    pub premium_asset: &'a str,
    pub settle_asset: &'a str,
    pub chain: &'a str,
    pub index: &'a str,
    pub settlement_price: Option<f64>,
}

/// One option's quote beyond the ordinary ticker fields, as `Ticker.option` declares
/// it. `None` is unpublished and serializes as null, never as zero.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TickerOption {
    pub mark_iv: Option<f64>,
    pub bid_iv: Option<f64>,
    pub ask_iv: Option<f64>,
    pub bid_size: Option<f64>,
    pub ask_size: Option<f64>,
    pub underlying_price: Option<f64>,
    pub forward_price: Option<f64>,
    pub greeks: Option<OptionGreeks>,
    pub min_price: Option<f64>,
    pub max_price: Option<f64>,
}

#[cfg(feature = "option-ticker-stream")]
impl TickerOption {
    pub(crate) fn write<'a>(&'a self, row: u32, w: &mut crate::wire::FrameWriter<'a>) {
        use crate::model::GreekConvention;
        let (code, units) = self.greeks.as_ref().map_or((u32::MAX, u32::MAX), |greeks| {
            let code = match greeks.convention {
                GreekConvention::Unmeasured => 0,
                GreekConvention::BsQuote => 1,
                GreekConvention::PaPremium => 2,
            };
            (code, w.string(&greeks.units))
        });
        w.u32(row);
        w.u32(code);
        w.u32(units);
        w.u32(0);
        let greek = |field: fn(&OptionGreeks) -> Option<f64>| self.greeks.as_ref().and_then(field);
        w.f64s(
            [
                self.mark_iv,
                self.bid_iv,
                self.ask_iv,
                self.bid_size,
                self.ask_size,
                self.underlying_price,
                self.forward_price,
                self.min_price,
                self.max_price,
                greek(|g| g.delta),
                greek(|g| g.gamma),
                greek(|g| g.theta),
                greek(|g| g.vega),
                greek(|g| g.rho),
            ]
            .map(|value| value.unwrap_or(f64::NAN)),
        );
    }
}

/// A chain row's ticker: an ordinary `Ticker` carrying `option`. On an option a bid
/// or ask of 0 is no quote.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OptionTicker {
    #[serde(flatten)]
    pub ticker: Ticker,
    pub option: TickerOption,
}

/// An option market with its terms, as `Market.option` declares them.
#[derive(Serialize)]
pub struct OptionMarket<'a> {
    #[serde(flatten)]
    pub market: &'a Market,
    pub option: OptionTerms<'a>,
}

/// `{ market, ticker }`, as `OptionChainRow` declares it.
#[derive(Serialize)]
pub struct ChainRow<'a, T: Serialize> {
    pub market: OptionMarket<'a>,
    pub ticker: T,
}

/// Chain order: expiry, then strike, then right.
pub fn sort_rows<T: Serialize>(rows: &mut [ChainRow<'_, T>]) {
    rows.sort_by(|left, right| {
        let (left, right) = (&left.market.option, &right.market.option);
        left.expiry
            .total_cmp(&right.expiry)
            .then_with(|| left.strike.total_cmp(&right.strike))
            .then_with(|| left.right.cmp(right.right))
    });
}

/// A published implied volatility, as a fraction. Venues send 0 or a negative value
/// when they cannot quote one, and no option trades at zero volatility, so those
/// are unknown rather than a measurement.
pub fn implied_volatility(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

fn is_option(product: &DerivativeProduct) -> bool {
    matches!(product.kind, ProductKind::Call | ProductKind::Put)
}

/// An option still listed: its market row is active. An expired row stays in the
/// catalogue for the positions that hold it, but no chain lists it.
fn is_listed(product: &DerivativeProduct, markets: &[Market]) -> bool {
    is_option(product)
        && markets
            .get(product.market as usize)
            .is_none_or(|market| market.active)
}

/// The terms of a complete option product; `None` for a future or an option whose
/// venue mapping left any term unknown, which is never invented here.
pub fn terms<'a>(product: &'a DerivativeProduct, market: &'a Market) -> Option<OptionTerms<'a>> {
    let right = match product.kind {
        ProductKind::Call => "call",
        ProductKind::Put => "put",
        ProductKind::Future => return None,
    };
    Some(OptionTerms {
        underlying: &product.underlying,
        expiry: product.expiry?,
        strike: product.strike?,
        right,
        style: "european",
        settlement: "cash",
        premium_asset: product.premium_asset.as_deref().unwrap_or(&market.quote),
        settle_asset: product.settlement_asset.as_deref().unwrap_or(&market.quote),
        chain: product.chain.as_deref()?,
        index: product.index.as_deref()?,
        settlement_price: product.settlement_price,
    })
}

/// Every chain the catalogue lists, by underlying then chain, each with its
/// distinct expiries ascending.
pub fn option_chains(
    products: &[DerivativeProduct],
    markets: &[Market],
) -> Vec<OptionChainSummary> {
    let mut chains: Vec<OptionChainSummary> = Vec::new();
    for product in products
        .iter()
        .filter(|product| is_listed(product, markets))
    {
        let (Some(chain), Some(index), Some(premium), Some(settle), Some(expiry)) = (
            product.chain.as_deref(),
            product.index.as_deref(),
            product.premium_asset.as_deref(),
            product.settlement_asset.as_deref(),
            product.expiry,
        ) else {
            continue;
        };
        match chains.iter_mut().find(|summary| summary.chain == chain) {
            Some(summary) => summary.expiries.push(expiry),
            None => chains.push(OptionChainSummary {
                chain: chain.into(),
                underlying: product.underlying.clone(),
                index: index.into(),
                premium_asset: premium.into(),
                settle_asset: settle.into(),
                expiries: vec![expiry],
            }),
        }
    }
    for summary in &mut chains {
        summary.expiries.sort_by(f64::total_cmp);
        summary.expiries.dedup();
    }
    chains.sort_by(|left, right| {
        left.underlying
            .cmp(&right.underlying)
            .then_with(|| left.chain.cmp(&right.chain))
    });
    chains
}

/// Names the underlying's sole listed chain on a query that names none, so a chain
/// listed while the read is in flight cannot widen it. Refuses, before anything is
/// sent, a query whose underlying lists no chain yet or several.
pub fn resolve_chain(
    products: Option<&[DerivativeProduct]>,
    markets: &[Market],
    query: &mut OptionChainQuery,
) -> Result<(), VenueError> {
    if query.chain.is_some() {
        return Ok(());
    }
    let mut chains: Vec<&str> = products
        .unwrap_or_default()
        .iter()
        .filter(|product| is_listed(product, markets) && product.underlying == query.underlying)
        .filter_map(|product| product.chain.as_deref())
        .collect();
    chains.sort_unstable();
    chains.dedup();
    let message = match chains.as_slice() {
        [chain] => {
            query.chain = Some((*chain).into());
            return Ok(());
        }
        [] => format!("{} lists no option chain yet", query.underlying),
        _ => format!(
            "{} has more than one option chain ({}); name one with `chain`",
            query.underlying,
            chains.join(", ")
        ),
    };
    Err(VenueError::new(message)
        .kind(ErrorKind::InvalidInput)
        .outcome(Outcome::NotSent))
}

/// Whether an option product answers the query. A named chain must match exactly.
pub fn matches(product: &DerivativeProduct, query: &OptionChainQuery) -> bool {
    product.underlying == query.underlying
        && is_option(product)
        && query
            .chain
            .as_deref()
            .is_none_or(|chain| product.chain.as_deref() == Some(chain))
        && query
            .expiry
            .is_none_or(|expiry| product.expiry == Some(expiry))
        && query.right.is_none_or(|right| {
            matches!(
                (right, product.kind),
                (OptionRight::Call, ProductKind::Call) | (OptionRight::Put, ProductKind::Put)
            )
        })
        && query
            .strike_min
            .is_none_or(|min| product.strike.is_some_and(|strike| strike >= min))
        && query
            .strike_max
            .is_none_or(|max| product.strike.is_some_and(|strike| strike <= max))
}

#[cfg(test)]
mod tests {
    #[test]
    fn unquoted_volatility_is_unknown_and_an_option_ticker_spells_unknown_as_null() {
        use super::{OptionTicker, TickerOption, implied_volatility};
        assert_eq!(
            [0.0, -1.0, f64::NAN, 0.62].map(implied_volatility),
            [None, None, None, Some(0.62)]
        );
        let row = OptionTicker {
            ticker: crate::model::Ticker {
                symbol: "BTC-C".into(),
                ..Default::default()
            },
            option: TickerOption {
                mark_iv: Some(0.5),
                ..Default::default()
            },
        };
        let json = serde_json::to_value(&row).unwrap();
        let mut expected = serde_json::to_value(&row.ticker).unwrap();
        expected["option"] = serde_json::to_value(&row.option).unwrap();
        assert_eq!(json, expected, "the ordinary ticker fields, then option");
        assert_eq!(json["symbol"], "BTC-C");
        assert_eq!(json["option"]["markIv"], 0.5);
        for field in [
            "bidIv",
            "askIv",
            "bidSize",
            "askSize",
            "underlyingPrice",
            "forwardPrice",
            "greeks",
            "minPrice",
            "maxPrice",
        ] {
            assert!(json["option"][field].is_null(), "{field}");
            assert!(json["option"].get(field).is_some(), "{field} is present");
        }
    }

    use super::*;

    fn option(
        market: u32,
        kind: ProductKind,
        chain: &str,
        settle: &str,
        expiry: f64,
    ) -> DerivativeProduct {
        DerivativeProduct {
            market,
            kind,
            underlying: "BTC".into(),
            expiry: Some(expiry),
            strike: Some(100_000.),
            settlement_asset: Some(settle.into()),
            premium_asset: Some(settle.into()),
            style: Some("european".into()),
            settlement: Some("cash".into()),
            chain: Some(chain.into()),
            index: Some(format!("BTC{settle}")),
            settlement_price: None,
        }
    }

    fn query(json: &str) -> OptionChainQuery {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn chains_group_by_chain_with_distinct_ascending_expiries() {
        let mut future = option(9, ProductKind::Future, "BTCUSDT", "USDT", 7.);
        future.chain = None;
        let mut incomplete = option(8, ProductKind::Call, "BTCUSDT", "USDT", 9.);
        incomplete.index = None;
        let products = [
            option(0, ProductKind::Call, "BTCUSDT", "USDT", 2.),
            option(1, ProductKind::Put, "BTCUSDT", "USDT", 1.),
            option(2, ProductKind::Call, "BTCUSDT", "USDT", 2.),
            option(3, ProductKind::Call, "BTCUSDC", "USDC", 3.),
            future,
            incomplete,
        ];
        assert_eq!(
            serde_json::to_value(option_chains(&products, &[])).unwrap(),
            serde_json::json!([
                {"chain":"BTCUSDC","underlying":"BTC","index":"BTCUSDC","premiumAsset":"USDC","settleAsset":"USDC","expiries":[3.0]},
                {"chain":"BTCUSDT","underlying":"BTC","index":"BTCUSDT","premiumAsset":"USDT","settleAsset":"USDT","expiries":[1.0,2.0]},
            ])
        );
    }

    #[test]
    fn a_query_resolves_to_the_sole_chain_or_is_refused() {
        let resolved = |products: Option<&[DerivativeProduct]>, json: &str| {
            let mut query = query(json);
            resolve_chain(products, &[], &mut query).map(|()| query.chain)
        };
        let single = [option(0, ProductKind::Call, "BTCUSDT", "USDT", 1.)];
        assert_eq!(
            resolved(Some(&single), r#"{"underlying":"BTC"}"#).unwrap(),
            Some("BTCUSDT".into())
        );
        let double = [
            option(0, ProductKind::Call, "BTCUSDT", "USDT", 1.),
            option(1, ProductKind::Put, "BTCUSDC", "USDC", 1.),
        ];
        let refusal = resolved(Some(&double), r#"{"underlying":"BTC"}"#).unwrap_err();
        assert_eq!(refusal.kind, Some(ErrorKind::InvalidInput));
        assert_eq!(refusal.outcome, Some(Outcome::NotSent));
        assert!(
            refusal.message.contains("BTCUSDC, BTCUSDT"),
            "{}",
            refusal.message
        );
        assert_eq!(
            resolved(Some(&double), r#"{"underlying":"BTC","chain":"BTCUSDC"}"#).unwrap(),
            Some("BTCUSDC".into())
        );
        for unlisted in [
            resolved(Some(&double), r#"{"underlying":"ETH"}"#),
            resolved(None, r#"{"underlying":"BTC"}"#),
        ] {
            let refusal = unlisted.unwrap_err();
            assert_eq!(refusal.kind, Some(ErrorKind::InvalidInput));
            assert_eq!(refusal.outcome, Some(Outcome::NotSent));
        }
    }

    #[test]
    fn a_named_chain_filters_rows_and_terms_carry_chain_index_and_settlement() {
        let usdc = option(1, ProductKind::Put, "BTCUSDC", "USDC", 1.);
        let named = query(r#"{"underlying":"BTC","chain":"BTCUSDT"}"#);
        assert!(matches(
            &option(0, ProductKind::Call, "BTCUSDT", "USDT", 1.),
            &named
        ));
        assert!(!matches(&usdc, &named));
        assert!(matches(
            &usdc,
            &query(r#"{"underlying":"BTC","right":"put"}"#)
        ));
        let market: Market = serde_json::from_str(
            r#"{"id":"x","symbol":"x","base":"BTC","quote":"USDC","active":true,
            "precision":{"amount":0.01,"price":5},
            "limits":{"amount":{"min":0.01,"max":1},"leverage":{"min":1,"max":1}}}"#,
        )
        .unwrap();
        let mut settled = usdc.clone();
        settled.settlement_price = Some(101_000.);
        assert_eq!(
            serde_json::to_value(terms(&settled, &market).unwrap()).unwrap(),
            serde_json::json!({"underlying":"BTC","expiry":1.0,"strike":100000.0,"right":"put",
                "style":"european","settlement":"cash","premiumAsset":"USDC","settleAsset":"USDC",
                "chain":"BTCUSDC","index":"BTCUSDC","settlementPrice":101000.0})
        );
        assert!(
            serde_json::to_value(terms(&usdc, &market).unwrap()).unwrap()["settlementPrice"]
                .is_null()
        );
        let mut unindexed = usdc;
        unindexed.index = None;
        assert!(terms(&unindexed, &market).is_none());
    }
}
