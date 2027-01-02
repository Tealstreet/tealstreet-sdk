//! Host-owned public data only. Account metadata and private state remain local.
use crate::model::{Candle, Ticker};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PublicFeedPolicy {
    #[default]
    Direct,
    Disabled,
    Shared,
}

/// Where the prices of a shared feed come from, as if it were a socket of the account's own.
pub const SHARED_FEED: crate::SocketId = crate::SocketId(u64::MAX);

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicFeedUpdate {
    /// What the provider brought so far is no longer current: its own connection dropped. Takes
    /// effect before the rest of this update. What it brings afterwards must be whole rows again.
    #[serde(default)]
    pub ended: bool,
    /// The same for these coins' prices alone, and for these books: one of the provider's several
    /// connections dropped, or it streams them no longer.
    #[serde(default)]
    pub ended_tickers: Vec<String>,
    #[serde(default)]
    pub ended_books: Vec<String>,
    #[serde(default)]
    pub tickers: Vec<PublicTicker>,
    #[serde(default)]
    pub books: Vec<PublicBook>,
    #[serde(default)]
    pub candles: Vec<PublicCandle>,
    pub message_handler_stats: Option<PublicMessageStats>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicMessageStats {
    pub replace: bool,
    pub rows: Vec<PublicMessageStat>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicMessageStat {
    pub group: u8,
    pub topic: String,
    pub subscribed: bool,
    pub active: bool,
    pub age_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicTicker {
    pub symbol: String,
    /// Negotiated source receipt times for last/mark/index; null means unobserved.
    pub observed_at: Option<[Option<f64>; 3]>,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: Option<f64>,
    pub mark: Option<f64>,
    pub index: Option<f64>,
    pub percentage: Option<f64>,
    pub open_interest: Option<f64>,
    pub funding_rate: Option<f64>,
    pub funding_time: Option<f64>,
    pub volume: Option<f64>,
    pub quote_volume: Option<f64>,
    /// Omitted preserves, null clears, a number replaces.
    #[serde(default, deserialize_with = "midpoint_update")]
    pub mid_price: Option<Option<f64>>,
}

fn midpoint_update<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<f64>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

impl PublicFeedUpdate {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.message_handler_stats.as_ref().is_some_and(|stats| {
            stats.rows.len() > 8192 * 512
                || stats.rows.iter().any(|row| {
                    row.group > 2
                        || row.topic.is_empty()
                        || row.age_ms.is_some_and(|age| !age.is_finite() || age < 0.)
                        || (row.active && (!row.subscribed || row.age_ms.is_none()))
                })
        }) {
            return Err("invalid shared public diagnostics");
        }
        if self.tickers.iter().any(|ticker| !ticker.valid())
            || self.candles.iter().any(|candle| {
                [
                    candle.timestamp,
                    candle.open,
                    candle.high,
                    candle.low,
                    candle.close,
                    candle.volume,
                ]
                .iter()
                .any(|value| !value.is_finite())
            })
        {
            return Err("public feed numbers must be finite");
        }
        if self
            .books
            .iter()
            .flat_map(|book| book.bids.iter().chain(&book.asks))
            .any(|(price, amount)| {
                !price.is_finite() || *price <= 0.0 || !amount.is_finite() || *amount < 0.0
            })
        {
            return Err("invalid public book level");
        }
        Ok(())
    }
}

impl PublicTicker {
    /// The whole row.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn of(row: &Ticker) -> Self {
        Self {
            symbol: row.symbol.clone(),
            observed_at: None,
            bid: Some(row.bid),
            ask: Some(row.ask),
            last: Some(row.last),
            mark: Some(row.mark),
            index: Some(row.index),
            percentage: Some(row.percentage),
            open_interest: Some(row.open_interest),
            funding_rate: Some(row.funding_rate),
            funding_time: Some(row.funding_time),
            volume: Some(row.volume),
            quote_volume: Some(row.quote_volume),
            mid_price: Some(row.mid_price),
        }
    }

    pub(crate) fn has_values(&self) -> bool {
        [
            self.bid,
            self.ask,
            self.last,
            self.mark,
            self.index,
            self.percentage,
            self.open_interest,
            self.funding_rate,
            self.funding_time,
            self.volume,
            self.quote_volume,
        ]
        .iter()
        .any(Option::is_some)
            || self.mid_price.is_some()
    }
    fn valid(&self) -> bool {
        [
            self.bid,
            self.ask,
            self.last,
            self.mark,
            self.index,
            self.percentage,
            self.open_interest,
            self.funding_rate,
            self.funding_time,
            self.volume,
            self.quote_volume,
        ]
        .iter()
        .flatten()
        .all(|value| value.is_finite())
            && self.mid_price.flatten().is_none_or(f64::is_finite)
            && self
                .observed_at
                .iter()
                .flatten()
                .flatten()
                .all(|time| time.is_finite() && *time >= 0.)
    }
    pub(crate) fn merge(&mut self, update: Self) {
        macro_rules! fields {
            ($($field:ident),*) => { $(if update.$field.is_some() { self.$field = update.$field; })* };
        }
        if update.observed_at.is_none()
            && [update.last, update.mark, update.index]
                .iter()
                .any(Option::is_some)
        {
            // A provider may restart on an older build behind the same shared port.
            self.observed_at = None;
        } else if self.observed_at.is_some() || update.observed_at.is_some() {
            let mut times = self.observed_at.unwrap_or([None; 3]);
            for (slot, value) in [update.last, update.mark, update.index]
                .into_iter()
                .enumerate()
            {
                if value.is_some() {
                    times[slot] = update.observed_at.and_then(|source| source[slot]);
                }
            }
            self.observed_at = Some(times);
        }
        fields!(
            bid,
            ask,
            last,
            mark,
            index,
            percentage,
            open_interest,
            funding_rate,
            funding_time,
            volume,
            quote_volume
        );
        if update.mid_price.is_some() {
            self.mid_price = update.mid_price;
        }
    }
    pub(crate) fn apply(&self, target: &mut Ticker) {
        macro_rules! fields {
            ($($field:ident),*) => { $(if let Some(value) = self.$field { target.$field = value; })* };
        }
        fields!(
            bid,
            ask,
            last,
            mark,
            index,
            percentage,
            open_interest,
            funding_rate,
            funding_time,
            volume,
            quote_volume
        );
        if let Some(mid_price) = self.mid_price {
            target.mid_price = mid_price;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicBook {
    pub symbol: String,
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicCandle {
    pub symbol: String,
    pub interval: crate::model::Interval,
    pub timestamp: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

impl PublicCandle {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn of(symbol: &str, interval: crate::model::Interval, candle: &Candle) -> Self {
        Self {
            symbol: symbol.to_owned(),
            interval,
            timestamp: candle.timestamp,
            open: candle.open,
            high: candle.high,
            low: candle.low,
            close: candle.close,
            volume: candle.volume,
        }
    }

    pub(crate) fn candle(&self) -> Candle {
        Candle {
            timestamp: self.timestamp,
            open: self.open,
            high: self.high,
            low: self.low,
            close: self.close,
            volume: self.volume,
        }
    }
}
