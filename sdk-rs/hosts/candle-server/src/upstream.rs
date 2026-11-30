//! Venue candle reads, shared across requests. The cache owner asks for each
//! miss with a range already aligned to bar starts, so at a candle boundary
//! every chart's request reduces to the same few bars whatever its own
//! millisecond `from`/`to`.

use serde_json::Value;
use std::future::Future;

#[derive(Default)]
pub struct UpstreamReads {}

impl UpstreamReads {
    /// One venue read for `series` (exchange and symbol) over the owner's `options`.
    pub async fn read<F: Future<Output = Result<Value, String>>>(
        &self,
        series: &str,
        options: &Value,
        now_ms: f64,
        fetch: impl Fn() -> F,
    ) -> Result<Value, String> {
        let _ = (series, options, now_ms);
        fetch().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    const HOLD_MS: f64 = 3_000.;
    const MINUTE: f64 = 60_000.;
    /// 2025-11-30T00:00:00Z, a minute boundary.
    const BOUNDARY: f64 = 1_764_460_800_000.;
    const SERIES: &str = "bybit|BTCUSDT";

    fn options(from: f64, to: f64, limit: f64) -> Value {
        json!({"interval": "1m", "from": from, "to": to, "limit": limit})
    }

    /// A venue answering every bar in the asked range, its close marking which read served it.
    #[derive(Default)]
    struct Venue {
        reads: Cell<u32>,
        /// The venue has not opened bars from here on yet.
        opens_before: Cell<Option<f64>>,
        fail_next: Cell<bool>,
    }

    impl Venue {
        async fn fetch(&self, options: &Value) -> Result<Value, String> {
            self.reads.set(self.reads.get() + 1);
            tokio::task::yield_now().await;
            if self.fail_next.replace(false) {
                return Err("Too many visits".into());
            }
            let (from, to) = (options["from"].as_f64().unwrap(), options["to"].as_f64().unwrap());
            let last = self.opens_before.get().map_or(to, |open| to.min(open - MINUTE));
            let read = f64::from(self.reads.get());
            let mut bars = Vec::new();
            let mut t = from;
            while t <= last {
                bars.push(json!({"timestamp": t, "open": 1., "high": 1., "low": 1., "close": read, "volume": 1.}));
                t += MINUTE;
            }
            Ok(Value::Array(bars))
        }
    }

    async fn read(reads: &UpstreamReads, venue: &Venue, options: Value, now: f64) -> Value {
        reads
            .read(SERIES, &options, now, || venue.fetch(&options))
            .await
            .expect("venue answered")
    }

    fn bars(candles: &Value) -> Vec<(f64, f64)> {
        candles
            .as_array()
            .unwrap()
            .iter()
            .map(|bar| (bar["timestamp"].as_f64().unwrap(), bar["close"].as_f64().unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn two_clients_reading_one_boundary_share_one_venue_read() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        // Client A, 150 ms past the boundary, has history through the bar
        // before last: the owner asks for the bar that just closed and the new one.
        let a = read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 298.), BOUNDARY + 150.).await;
        // Client B asked a range a few ms different, 700 ms later. A's read
        // cached the closed bar, so B's owner asks only for the forming bar.
        let b = read(&reads, &venue, options(BOUNDARY, BOUNDARY, 2.), BOUNDARY + 850.).await;
        assert_eq!(venue.reads.get(), 1, "one venue read per boundary, not one per client");
        assert_eq!(bars(&a), [(BOUNDARY - MINUTE, 1.), (BOUNDARY, 1.)]);
        assert_eq!(bars(&b), [(BOUNDARY, 1.)], "trimmed to B's own range");
    }

    #[tokio::test]
    async fn concurrent_boundary_reads_with_different_limits_share_one_venue_read() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        let range = |limit| options(BOUNDARY - MINUTE, BOUNDARY, limit);
        let other = range(5000.);
        let (a, b, c) = tokio::join!(
            read(&reads, &venue, range(298.), BOUNDARY + 150.),
            read(&reads, &venue, range(1000.), BOUNDARY + 160.),
            reads.read("bybit|ETHUSDT", &other, BOUNDARY + 170., || venue.fetch(&other)),
        );
        assert_eq!(venue.reads.get(), 2, "BTCUSDT once, ETHUSDT once");
        assert_eq!(a, b);
        assert_eq!(bars(&a).len(), 2);
        assert_eq!(bars(&c.unwrap()).len(), 2);
    }

    #[tokio::test]
    async fn a_forming_bar_is_never_served_from_the_hold_once_it_closes() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        let forming = BOUNDARY;
        read(&reads, &venue, options(forming, forming, 1.), forming + MINUTE - 1_000.).await;
        // 50 ms after that bar closed, inside the hold window: its final values come from the venue.
        let closed = read(&reads, &venue, options(forming, forming, 1.), forming + MINUTE + 50.).await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&closed), [(forming, 2.)]);
    }

    #[tokio::test]
    async fn the_hold_expires() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        read(&reads, &venue, options(BOUNDARY, BOUNDARY, 1.), BOUNDARY + 150.).await;
        let later = read(&reads, &venue, options(BOUNDARY, BOUNDARY, 1.), BOUNDARY + 150. + HOLD_MS).await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&later), [(BOUNDARY, 2.)]);
    }

    #[tokio::test]
    async fn a_read_without_its_forming_bar_is_not_held() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        venue.opens_before.set(Some(BOUNDARY));
        let early = read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 2.), BOUNDARY + 20.).await;
        assert_eq!(bars(&early), [(BOUNDARY - MINUTE, 1.)]);
        venue.opens_before.set(None);
        let later = read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 2.), BOUNDARY + 400.).await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&later), [(BOUNDARY - MINUTE, 2.), (BOUNDARY, 2.)]);
    }

    #[tokio::test]
    async fn a_truncated_read_answers_only_its_own_request() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        // Which end a venue keeps under a short limit is its own choice, so
        // such a read is neither shared with nor held for a full one.
        let (short, full) = tokio::join!(
            read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 1.), BOUNDARY + 150.),
            read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 2.), BOUNDARY + 150.),
        );
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&short).len(), 2, "the fake venue ignores limit");
        assert_eq!(bars(&full).len(), 2);
        read(&reads, &venue, options(BOUNDARY - MINUTE, BOUNDARY, 1.), BOUNDARY + 300.).await;
        assert_eq!(venue.reads.get(), 3);
    }

    #[tokio::test]
    async fn a_failed_read_is_not_held() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        venue.fail_next.set(true);
        let range = options(BOUNDARY, BOUNDARY, 1.);
        let failed = reads.read(SERIES, &range, BOUNDARY + 150., || venue.fetch(&range)).await;
        assert_eq!(failed, Err("Too many visits".to_owned()));
        let retried = read(&reads, &venue, range.clone(), BOUNDARY + 300.).await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&retried), [(BOUNDARY, 2.)]);
    }
}
