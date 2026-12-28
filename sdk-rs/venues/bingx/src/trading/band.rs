//! BingX's cancelReplace keeps nothing when its replacement is refused, so a LIMIT
//! price move outside the tradingRules band (101211) is refused before anything is sent.
use super::*;
use crate::wire::{Daily, Premium, number};
use safe_cex_engine::request_context::plan::{CallTerms, RetryWindow};
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};

const TRADING_RULES: &str = "/openApi/swap/v1/tradingRules";
/// The ratios are per-symbol configuration; a cached band is reused for ten minutes.
const BAND_TTL_MS: f64 = 600_000.0;
const BAND_CAP: usize = 256;
// TODO(TEAL-51): BingX does not say which reference the ratios multiply. Until a keyed
// live test settles it, a move is refused only when it is outside the band for all three.
const REFERENCES: [StopTriggerType; 3] = [
    StopTriggerType::MarkPrice,
    StopTriggerType::IndexPrice,
    StopTriggerType::LastPrice,
];

/// tradingRules limit-price ratios for one symbol.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PriceBand {
    pub buy_min: f64,
    pub buy_max: f64,
    pub sell_min: f64,
    pub sell_max: f64,
}
impl PriceBand {
    fn valid(&self) -> bool {
        [(self.buy_min, self.buy_max), (self.sell_min, self.sell_max)]
            .iter()
            .all(|(min, max)| min.is_finite() && max.is_finite() && *min > 0.0 && min < max)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rules {
    #[serde(deserialize_with = "number")]
    buy_min_price: f64,
    #[serde(deserialize_with = "number")]
    buy_max_price: f64,
    #[serde(deserialize_with = "number")]
    sell_min_price: f64,
    #[serde(deserialize_with = "number")]
    sell_max_price: f64,
}
#[derive(Deserialize)]
struct Reply<T> {
    data: T,
}
pub(super) fn accepted(response: Response<'_>) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Envelope {
        code: i64,
        #[serde(default)]
        msg: String,
    }
    if !(200..300).contains(&response.status) {
        return Err(format!("BingX HTTP {}", response.status));
    }
    match serde_json::from_str::<Envelope>(response.body) {
        Ok(Envelope { code: 0, .. }) => Ok(()),
        Ok(Envelope { code, msg }) => Err(format!("BingX {code}: {msg}")),
        Err(e) => Err(format!("invalid BingX response: {e}")),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Need {
    Rules,
    Premium,
    Daily,
}

/// The order being moved and its rounded new price.
#[derive(Clone)]
pub(super) struct BandCheck {
    pub order: Order,
    pub market_id: String,
    pub price: f64,
}
impl BandCheck {
    pub(super) fn need(&self, trading: &Trading, now: f64) -> Option<Need> {
        if trading.price_band(&self.market_id, now).is_none() {
            return Some(Need::Rules);
        }
        let fresh = |source| trading.reference(&self.order.symbol, source, now).is_some();
        if !fresh(StopTriggerType::MarkPrice) || !fresh(StopTriggerType::IndexPrice) {
            Some(Need::Premium)
        } else if !fresh(StopTriggerType::LastPrice) {
            Some(Need::Daily)
        } else {
            None
        }
    }

    /// Judged now when every receipt is fresh; admission reads what is missing,
    /// and the first destructive write's final Claim judges it again.
    pub(super) fn gate(
        self,
        trading: &Trading,
        store: &safe_cex_engine::Store,
        now: f64,
    ) -> Result<Self, String> {
        if self.need(trading, now).is_none() {
            self.check(trading, store, now).map_err(|e| e.message)?;
        }
        Ok(self)
    }

    pub(super) fn check(
        &self,
        trading: &Trading,
        store: &safe_cex_engine::Store,
        now: f64,
    ) -> Result<(), VenueError> {
        let symbol = &self.order.symbol;
        let refuse = |cause: &str| {
            let mut error = not_sent(format!(
                "Your {symbol} limit order was not moved: {cause}; order not changed"
            ))
            .kind(ErrorKind::InvalidInput);
            error.presents = true;
            error
        };
        if store.order(&self.order.id) != Some(&self.order) {
            return Err(refuse("the order changed or filled"));
        }
        let band = trading
            .price_band(&self.market_id, now)
            .ok_or_else(|| refuse("BingX price band unavailable"))?;
        let (min, max, words) = match self.order.side {
            OrderSide::Buy => (band.buy_min, band.buy_max, "buy"),
            OrderSide::Sell => (band.sell_min, band.sell_max, "sell"),
        };
        let mut allowed = (f64::INFINITY, 0.0_f64);
        for source in REFERENCES {
            let reference = trading
                .reference(symbol, source, now)
                .ok_or_else(|| refuse("BingX price band unavailable (reference stale)"))?;
            let (low, high) = (min * reference, max * reference);
            if (low..=high).contains(&self.price) {
                return Ok(());
            }
            allowed = (allowed.0.min(low), allowed.1.max(high));
        }
        let step = store.market(symbol).map_or(0.0, |m| m.precision.price);
        Err(refuse(&format!(
            "{} is outside BingX's allowed {words} price range of {} to {}",
            self.price,
            num::adjust(allowed.0, step),
            num::adjust(allowed.1, step),
        )))
    }
}

pub struct BandRead {
    entry: Entry,
    context: Context,
    command: CommandId,
    job: Job,
    need: Need,
    reads: u8,
}
impl BandRead {
    pub(crate) fn reject(&self, cx: &mut Cx<'_, Pending>, cause: &str) {
        let symbol = &self.job.band.as_ref().expect("band read").order.symbol;
        let mut error = not_sent(format!(
            "Your {symbol} limit order was not moved: BingX price band unavailable ({cause}); order not changed"
        ))
        .kind(ErrorKind::InvalidInput);
        error.presents = true;
        self.entry.reject(cx, error);
    }
}

impl Trading {
    pub fn observe_price_band(&mut self, id: &str, band: PriceBand, now: f64) {
        if !band.valid() || !now.is_finite() {
            return;
        }
        if self.price_bands.len() >= BAND_CAP && !self.price_bands.contains_key(id) {
            self.price_bands
                .retain(|_, (_, at)| (0.0..=BAND_TTL_MS).contains(&(now - *at)));
            if self.price_bands.len() >= BAND_CAP {
                self.price_bands.clear();
            }
        }
        self.price_bands.insert(id.to_owned(), (band, now));
    }

    fn price_band(&self, id: &str, now: f64) -> Option<PriceBand> {
        let (band, at) = self.price_bands.get(id)?;
        (now.is_finite() && (0.0..=BAND_TTL_MS).contains(&(now - at))).then_some(*band)
    }

    fn reference(&self, symbol: &str, source: StopTriggerType, now: f64) -> Option<f64> {
        self.references.get(symbol)?.get(source, now)
    }

    pub(super) fn read_band(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        entry: Entry,
        command: CommandId,
        job: Job,
        need: Need,
        reads: u8,
    ) {
        let band = job.band.as_ref().expect("band read");
        let params = Params::new().str("symbol", &band.market_id);
        let (path, params) = match need {
            // Unsigned, but BingX requires a timestamp on this endpoint.
            Need::Rules => (
                TRADING_RULES,
                params.integer("timestamp", cx.protocol_stamp_ms() as u64),
            ),
            Need::Premium => (crate::paths::PREMIUM, params),
            Need::Daily => (crate::paths::DAILY, params),
        };
        let Entry::Preflight(owner, _) = &entry else {
            return;
        };
        let context = match cx.preflight_public_read_context(
            owner,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
            CallTerms {
                wait_ms: 0,
                timeout_ms: 20_000,
                attempts: 1,
                retry_window: RetryWindow::FreshAttempt,
            },
        ) {
            Ok(context) => context,
            Err(error) => {
                entry.reject(cx, error.venue_error().outcome(Outcome::NotSent));
                return;
            }
        };
        let (url, _, body) = crate::sign::dispatch::unsigned(Method::Get, path, &params);
        let read = BandRead {
            entry,
            context: context.clone(),
            command,
            job,
            need,
            reads: reads + 1,
        };
        if let Err((pending, error)) = cx.request_managed_with_headers(
            context,
            None,
            Method::Get,
            url,
            crate::sign::unsigned_headers(Method::Get),
            body,
            Pending::PriceBand(Box::new(read)),
        ) {
            let Pending::PriceBand(read) = pending else {
                unreachable!("price band pending")
            };
            read.reject(cx, &error.venue_error().message);
        }
    }

    pub(crate) fn band_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        read: BandRead,
        response: Response<'_>,
    ) {
        let Entry::Preflight(owner, _) = &read.entry else {
            return;
        };
        if cx
            .validate_preflight_delivery(owner, &read.context)
            .is_err()
        {
            return;
        }
        if let Err(cause) = self.observe_band_reply(cx, &read, response) {
            read.reject(cx, &cause);
            return;
        }
        if let Err(error) = cx.finish_preflight_call(owner, &read.context) {
            read.entry
                .reject(cx, error.venue_error().outcome(Outcome::NotSent));
            return;
        }
        let band = read.job.band.as_ref().expect("band read");
        match band.need(self, cx.now) {
            Some(next) if next != read.need && read.reads < 3 => {
                self.read_band(cx, read.entry, read.command, read.job, next, read.reads)
            }
            Some(_) => read.reject(cx, "public read did not arrive fresh"),
            // A closing limit's protective guard is re-judged after the reads, as at planning.
            None => match band.check(self, cx.store, cx.now).and_then(|()| {
                read.job.guard.as_ref().map_or(Ok(()), |guard| {
                    guard.check(cx.store, &self.references, cx.now)
                })
            }) {
                Err(error) => read.entry.reject(cx, error),
                Ok(()) => {
                    self.admit_job(cx, credentials, read.entry, read.command, read.job, |_| {})
                }
            },
        }
    }

    fn observe_band_reply(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: &BandRead,
        response: Response<'_>,
    ) -> Result<(), String> {
        accepted(response)?;
        let band = read.job.band.as_ref().expect("band read");
        let invalid = |e: serde_json::Error| format!("invalid BingX response: {e}");
        let quotes = match read.need {
            Need::Rules => {
                let rules = serde_json::from_str::<Reply<Rules>>(response.body)
                    .map_err(invalid)?
                    .data;
                let rules = PriceBand {
                    buy_min: rules.buy_min_price,
                    buy_max: rules.buy_max_price,
                    sell_min: rules.sell_min_price,
                    sell_max: rules.sell_max_price,
                };
                if !rules.valid() {
                    return Err("tradingRules ratios are unusable".into());
                }
                self.observe_price_band(&band.market_id, rules, cx.now);
                return Ok(());
            }
            Need::Premium => {
                let row =
                    serde_json::from_str::<Reply<Premium<'_>>>(response.body).map_err(invalid)?;
                (row.data.symbol == band.market_id)
                    .then(|| {
                        vec![
                            (StopTriggerType::MarkPrice, row.data.mark_price),
                            (StopTriggerType::IndexPrice, row.data.index_price),
                        ]
                    })
                    .ok_or("premiumIndex named another symbol")?
            }
            Need::Daily => {
                let row =
                    serde_json::from_str::<Reply<Daily<'_>>>(response.body).map_err(invalid)?;
                (row.data.symbol == band.market_id)
                    .then(|| vec![(StopTriggerType::LastPrice, row.data.last_price)])
                    .ok_or("ticker named another symbol")?
            }
        };
        let symbol = &band.order.symbol;
        for (source, value) in quotes {
            if !value.is_finite() || value <= 0.0 {
                return Err("public reference is not a positive price".into());
            }
            // A Store mismatch cannot authorize an older row over a newer receipt.
            if self
                .references
                .get(symbol)
                .is_some_and(|r| r.received_after(source, cx.now))
            {
                continue;
            }
            cx.store.update_ticker(symbol, |ticker| match source {
                StopTriggerType::LastPrice => ticker.last = value,
                StopTriggerType::MarkPrice => ticker.mark = value,
                StopTriggerType::IndexPrice => ticker.index = value,
            });
            self.observe_reference(symbol, source, value, cx.now);
        }
        Ok(())
    }
}
