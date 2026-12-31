//! Unsigned candle commands borrow the engine's prepared HTTP authority.
use crate::{Pending, PhemexPerpetuals, resolution};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::model::Interval;
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};
use safe_cex_engine::{Cx, Method, Venue};

/// A kline read's `from` and `to` in Unix seconds. Phemex leaves out a candle that opens exactly at
/// `to`, which callers count as part of the window, so the end is one second later; a page ending
/// beside stored candles otherwise lost its newest one for good (TEAL-1389). It refuses `from` below 1.
pub(crate) fn kline_window(
    resolution: u32,
    limit: Option<u32>,
    from_ms: Option<f64>,
    to_ms: f64,
) -> (f64, f64) {
    let to = (to_ms / 1000.).floor() + 1.;
    let newest = |count: u32| to - resolution as f64 * count.min(1000) as f64;
    let from = match limit.filter(|count| *count > 0) {
        Some(count) => newest(count),
        None => from_ms.map_or_else(|| newest(500), |from| (from / 1000.).floor()),
    };
    (from.max(1.), to)
}

impl PhemexPerpetuals {
    pub(crate) fn fetch_public_candles(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        interval: Interval,
        limit: Option<u32>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
    ) {
        let Ok(context) = cx.admit_http_command(Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }) else {
            return;
        };
        if cx.now < self.paused_until {
            let _ = cx.fail_context(
                &context,
                safe_cex_engine::VenueError::new(
                    "Phemex requests are rate limited; candle read was not sent",
                )
                .kind(safe_cex_engine::ErrorKind::RateLimited)
                .retry_after_ms(self.paused_until - cx.now),
            );
            return;
        }
        let Some(n) = resolution(interval) else {
            let _ = cx.fail_context(&context, interval.unsupported("Phemex"));
            return;
        };
        let to = to_ms.unwrap_or(cx.protocol_now());
        let (from, to) = kline_window(n, limit, from_ms, to);
        let url = format!(
            "{}/exchange/public/md/v2/kline/list?symbol={}&resolution={n}&from={from:.0}&to={to:.0}",
            self.rest(),
            safe_cex_engine::url::encode(self.native_symbol(symbol)),
        );
        match cx.request_managed(
            context.clone(),
            None,
            Method::Get,
            url,
            None,
            Pending::PublicCandles {
                context,
                rows: vec![],
                invalid: false,
            },
        ) {
            Ok(id) => cx.stream_response(id, ArrayAt::Path(&["data", "rows"])),
            Err((pending, reason)) => self.on_sign_error(cx, pending, reason.venue_error()),
        }
    }
}
