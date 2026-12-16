//! Typed public payloads and their safe-cex projections.
use safe_cex_engine::de::Number;
use safe_cex_engine::model::{Candle, Interval, Limits, Market, MinMax, Precision, Ticker};
use serde::Deserialize;
use std::borrow::Cow;

#[derive(Debug, Deserialize)]
pub struct Instrument<'a> {
    #[serde(borrow)]
    pub instrument_type: Cow<'a, str>,
    #[serde(borrow)]
    pub instrument_name: Cow<'a, str>,
    #[serde(borrow)]
    pub base_currency: Cow<'a, str>,
    #[serde(borrow)]
    pub quote_currency: Cow<'a, str>,
    pub is_active: bool,
    pub tick_size: Number,
    pub amount_step: Number,
    pub minimum_amount: Number,
    #[serde(default)]
    pub maximum_amount: Option<Number>,
    #[serde(default)]
    pub maker_fee_rate: Option<Number>,
    #[serde(default)]
    pub taker_fee_rate: Option<Number>,
    #[serde(default)]
    pub base_fee: Option<Number>,
    #[serde(borrow)]
    pub base_asset_address: Cow<'a, str>,
    #[serde(borrow)]
    pub base_asset_sub_id: Cow<'a, str>,
    pub perp_details: Option<PerpDetails>,
    pub option_details: Option<crate::option_markets::OptionDetails>,
    pub risk_universe_id: Option<u32>,
}
#[derive(Debug, Deserialize)]
pub struct PerpDetails {
    pub srm_perp_margin_requirements: Option<MarginRequirements>,
}
#[derive(Debug, Deserialize)]
pub struct MarginRequirements {
    #[serde(default)]
    pub max_leverage: Option<Number>,
    #[serde(default)]
    pub im_perp_req: Option<Number>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SigningIdentity {
    pub base_asset_address: String,
    pub base_asset_sub_id: String,
    pub base_fee: Option<f64>,
    pub maker_fee_rate: Option<f64>,
    pub taker_fee_rate: Option<f64>,
}
impl Instrument<'_> {
    pub fn project(&self) -> Option<(Market, SigningIdentity)> {
        if self.instrument_type != "perp"
            || self.instrument_name != format!("{}-PERP", self.base_currency)
            || [self.tick_size.0, self.amount_step.0, self.minimum_amount.0]
                .iter()
                .any(|v| !v.is_finite() || *v <= 0.)
        {
            return None;
        }
        let margin = self
            .perp_details
            .as_ref()
            .and_then(|p| p.srm_perp_margin_requirements.as_ref());
        let leverage = margin
            .and_then(|m| {
                m.max_leverage
                    .map(|n| n.0)
                    .or_else(|| m.im_perp_req.filter(|n| n.0 > 0.).map(|n| 1. / n.0))
            })
            .unwrap_or(1.);
        let mut market = self.common_market();
        market.limits.leverage.max = leverage;
        let identity = SigningIdentity {
            base_asset_address: self.base_asset_address.to_string(),
            base_asset_sub_id: self.base_asset_sub_id.to_string(),
            base_fee: self.base_fee.map(|n| n.0),
            maker_fee_rate: self.maker_fee_rate.map(|n| n.0),
            taker_fee_rate: self.taker_fee_rate.map(|n| n.0),
        };
        Some((market, identity))
    }

    pub(crate) fn common_market(&self) -> Market {
        Market {
            id: self.instrument_name.to_string(),
            symbol: format!("{}{}", self.base_currency, self.quote_currency),
            pretty_symbol: None,
            base: self.base_currency.to_string(),
            quote: self.quote_currency.to_string(),
            active: self.is_active,
            precision: Precision {
                amount: self.amount_step.0,
                price: self.tick_size.0,
            },
            limits: Limits {
                amount: MinMax {
                    min: self.minimum_amount.0,
                    max: self.maximum_amount.map_or(9_007_199_254_740_991., |n| n.0),
                },
                leverage: MinMax { min: 1., max: 1. },
                price: None,
            },
            contract_size: Some(1.),
            is_expiring: Some(false),
            is_inverse: Some(false),
            is_spot: Some(false),
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: true,
            taker_fee: self.taker_fee_rate.map(|n| n.0),
            maker_fee: self.maker_fee_rate.map(|n| n.0),
        }
    }
}
#[derive(Debug, Default, Deserialize)]
pub struct SlimTicker {
    #[serde(default)]
    pub t: Option<Number>,
    #[serde(default)]
    pub b: Option<Number>,
    #[serde(default)]
    pub a: Option<Number>,
    #[serde(rename = "B")]
    pub bid_size: Option<Number>,
    #[serde(rename = "A")]
    pub ask_size: Option<Number>,
    pub option_pricing: Option<crate::option_markets::OptionPricing>,
    #[serde(rename = "M", default)]
    pub mark: Option<Number>,
    #[serde(rename = "I", default)]
    pub index: Option<Number>,
    #[serde(default, deserialize_with = "present_number")]
    pub f: Option<Option<Number>>,
    #[serde(default)]
    pub stats: Option<Stats>,
    /// The lowest and highest price an order may carry now; a market order's limit.
    #[serde(default)]
    pub minp: Option<Number>,
    #[serde(default)]
    pub maxp: Option<Number>,
}
#[derive(Debug, Default, Deserialize)]
pub struct Stats {
    #[serde(default)]
    pub p: Option<Number>,
    #[serde(default)]
    pub oi: Option<Number>,
    #[serde(default)]
    pub c: Option<Number>,
    #[serde(default)]
    pub v: Option<Number>,
}
fn present_number<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<Number>>, D::Error> {
    Option::<Number>::deserialize(deserializer).map(Some)
}
impl SlimTicker {
    /// Updates the held `(minp, maxp)` band from whichever bound the row carries.
    pub fn bounds(&self, band: &mut (f64, f64)) {
        if let Some(n) = self.minp.filter(|n| n.0.is_finite() && n.0 > 0.) {
            band.0 = n.0;
        }
        if let Some(n) = self.maxp.filter(|n| n.0.is_finite() && n.0 > 0.) {
            band.1 = n.0;
        }
    }
    pub fn apply(&self, ticker: &mut Ticker) {
        self.apply_prices(ticker);
        if let Some(n) = self.f {
            ticker.funding_rate = n.map_or(0., |value| value.0);
        }
        if let Some(n) = self.t {
            ticker.funding_time = (n.0 / 3_600_000.).floor() * 3_600_000. + 3_600_000.;
        }
    }

    pub(crate) fn apply_prices(&self, ticker: &mut Ticker) {
        if let Some(n) = self.b {
            ticker.bid = n.0;
        }
        if let Some(n) = self.a {
            ticker.ask = n.0;
        }
        if let Some(n) = self.mark {
            ticker.mark = n.0;
            ticker.last = n.0;
        }
        if let Some(n) = self.index {
            ticker.index = n.0;
        }
        if let Some(stats) = &self.stats {
            if let Some(n) = stats.p {
                ticker.percentage = n.0 * 100.;
            }
            if let Some(n) = stats.oi {
                ticker.open_interest = n.0;
            }
            if let Some(n) = stats.c {
                ticker.volume = n.0;
            }
            if let Some(n) = stats.v {
                ticker.quote_volume = n.0;
            }
        }
    }
}
#[derive(Debug, Deserialize)]
pub struct CandleRow {
    pub timestamp: Number,
    pub open_price: Number,
    pub high_price: Number,
    pub low_price: Number,
    pub close_price: Number,
    pub volume_contracts: Number,
}
impl From<CandleRow> for Candle {
    fn from(row: CandleRow) -> Self {
        Self {
            timestamp: row.timestamp.0,
            open: row.open_price.0,
            high: row.high_price.0,
            low: row.low_price.0,
            close: row.close_price.0,
            volume: row.volume_contracts.0,
        }
    }
}
pub fn period(interval: Interval) -> Option<&'static str> {
    use Interval::*;
    Some(match interval {
        M1 => "60",
        M5 => "300",
        M15 => "900",
        M30 => "1800",
        H1 => "3600",
        H4 => "14400",
        H8 => "28800",
        D1 => "86400",
        W1 => "604800",
        _ => return None,
    })
}
