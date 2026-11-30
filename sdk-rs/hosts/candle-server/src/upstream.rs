//! Venue candle reads, shared across requests. The cache owner asks for each
//! miss with a range already aligned to bar starts, so at a candle boundary
//! every chart's request reduces to the same few bars whatever its own
//! millisecond `from`/`to`.

use crate::calendar::{self, normalize_epoch_to_seconds};
use crate::handlers::InFlight;
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap, future::Future};

/// How long a read ending in the forming bar answers later reads of that bar.
/// The forming bar served is at most this stale, and never outlives the bar.
pub const FORMING_HOLD_MS: f64 = 3_000.;

/// The owner's upstream `options`: bar-aligned `from`/`to` in ms, and `limit`.
struct Range {
    interval: String,
    from: f64,
    to: f64,
    limit: f64,
}

impl Range {
    fn parse(options: &Value) -> Option<Self> {
        let interval = options["interval"].as_str()?;
        calendar::interval_seconds(interval)?;
        Some(Self {
            interval: interval.to_owned(),
            from: options["from"].as_f64()?,
            to: options["to"].as_f64()?,
            limit: options["limit"].as_f64()?,
        })
    }

    /// Whether the limit covers every bar. Its exact value differs per client
    /// and then changes only how many real bars before `from` a venue adds
    /// (Bybit reads the newest `limit` up to `to`), so it does not tell reads apart.
    fn complete(&self) -> bool {
        self.limit >= calendar::chart_candles_in_range(&self.interval, self.from, self.to)
    }

    /// Whether `to`'s bar had closed by `now_ms`: `now_ms` falls in a later bar.
    fn closed_at(&self, now_ms: f64) -> bool {
        calendar::chart_candles_in_range(&self.interval, self.to, now_ms) > 1.
    }
}

/// A complete read whose range ended in the bar forming when it started, so
/// every earlier bar in it had already closed.
struct Held {
    from: f64,
    to: f64,
    /// The hold window's end, or the forming bar's close if sooner.
    until: f64,
    candles: Vec<Value>,
}

fn timestamp_ms(candle: &Value) -> Option<f64> {
    candle["timestamp"]
        .as_f64()
        .map(|timestamp| normalize_epoch_to_seconds(timestamp) * 1000.)
}

#[derive(Default)]
pub struct UpstreamReads {
    in_flight: InFlight<Result<Value, String>>,
    /// The latest forming-bar read per series and interval.
    held: RefCell<HashMap<String, Held>>,
}

impl UpstreamReads {
    /// One venue read for `series` (exchange and symbol) over the owner's
    /// `options`: from a held forming-bar read covering it, from the same read
    /// already in flight, or from `fetch`.
    pub async fn read<F: Future<Output = Result<Value, String>>>(
        &self,
        series: &str,
        options: &Value,
        now_ms: f64,
        fetch: impl Fn() -> F,
    ) -> Result<Value, String> {
        let Some(range) = Range::parse(options) else {
            return fetch().await;
        };
        let held_key = format!("{series}|{}", range.interval);
        let complete = range.complete();
        // Which end a venue keeps under a short limit is its own choice, so a
        // truncated read shares only with identical ones and is never held.
        let limit = if complete {
            if let Some(candles) = self.held(&held_key, &range, now_ms) {
                return Ok(candles);
            }
            "all".to_owned()
        } else {
            range.limit.to_string()
        };
        // A reader past the close of `to`'s bar persists what it gets as that
        // bar's final values, so it never joins a read that started before the close.
        let phase = if range.closed_at(now_ms) {
            "closed"
        } else {
            "forming"
        };
        let key = format!("{held_key}|{}|{}|{limit}|{phase}", range.from, range.to);
        self.in_flight
            .share(key, || async {
                let result = fetch().await;
                if complete && let Ok(candles) = &result {
                    self.hold(&held_key, &range, now_ms, candles);
                }
                result
            })
            .await
    }

    fn held(&self, key: &str, range: &Range, now_ms: f64) -> Option<Value> {
        let held = self.held.borrow();
        let held = held.get(key)?;
        if now_ms >= held.until || held.to != range.to || held.from > range.from {
            return None;
        }
        Some(Value::Array(
            held.candles
                .iter()
                .filter(|candle| {
                    timestamp_ms(candle).is_some_and(|t| range.from <= t && t <= range.to)
                })
                .cloned()
                .collect(),
        ))
    }

    /// Holds a read that started inside the bar it ends with and carries that bar.
    fn hold(&self, key: &str, range: &Range, started_ms: f64, candles: &Value) {
        if calendar::is_calendar(&range.interval) {
            return;
        }
        let (Some(seconds), Some(candles)) = (
            calendar::interval_seconds(&range.interval),
            candles.as_array(),
        ) else {
            return;
        };
        let bar_ms = seconds * 1000.;
        let forming = (started_ms / bar_ms).floor() * bar_ms;
        if range.to != forming || !candles.iter().any(|c| timestamp_ms(c) == Some(forming)) {
            return;
        }
        let mut held = self.held.borrow_mut();
        held.retain(|_, entry| entry.until > started_ms);
        held.insert(
            key.to_owned(),
            Held {
                from: range.from,
                to: range.to,
                until: (started_ms + FORMING_HOLD_MS).min(forming + bar_ms),
                candles: candles.clone(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    const MINUTE: f64 = 60_000.;
    /// 2025-11-30T00:00:00Z, a minute boundary.
    const BOUNDARY: f64 = 1_764_460_800_000.;
    const SERIES: &str = "bybit|BTCUSDT";

    fn options(from: f64, to: f64, limit: f64) -> Value {
        options_in("1m", from, to, limit)
    }

    fn options_in(interval: &str, from: f64, to: f64, limit: f64) -> Value {
        json!({"interval": interval, "from": from, "to": to, "limit": limit})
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
            let read = f64::from(self.reads.get());
            tokio::task::yield_now().await;
            if self.fail_next.replace(false) {
                return Err("Too many visits".into());
            }
            let (from, to) = (
                options["from"].as_f64().unwrap(),
                options["to"].as_f64().unwrap(),
            );
            let last = self
                .opens_before
                .get()
                .map_or(to, |open| to.min(open - MINUTE));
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
            .map(|bar| {
                (
                    bar["timestamp"].as_f64().unwrap(),
                    bar["close"].as_f64().unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn two_clients_reading_one_boundary_share_one_venue_read() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        // Client A, 150 ms past the boundary, has history through the bar
        // before last: the owner asks for the bar that just closed and the new one.
        let a = read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 298.),
            BOUNDARY + 150.,
        )
        .await;
        // Client B asked a range a few ms different, 700 ms later. A's read
        // cached the closed bar, so B's owner asks only for the forming bar.
        let b = read(
            &reads,
            &venue,
            options(BOUNDARY, BOUNDARY, 2.),
            BOUNDARY + 850.,
        )
        .await;
        assert_eq!(
            venue.reads.get(),
            1,
            "one venue read per boundary, not one per client"
        );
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
            reads.read("bybit|ETHUSDT", &other, BOUNDARY + 170., || venue
                .fetch(&other)),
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
        read(
            &reads,
            &venue,
            options(forming, forming, 1.),
            forming + MINUTE - 1_000.,
        )
        .await;
        // 50 ms after that bar closed, inside the hold window: its final values come from the venue.
        let closed = read(
            &reads,
            &venue,
            options(forming, forming, 1.),
            forming + MINUTE + 50.,
        )
        .await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&closed), [(forming, 2.)]);
    }

    #[tokio::test]
    async fn the_hold_expires() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        read(
            &reads,
            &venue,
            options(BOUNDARY, BOUNDARY, 1.),
            BOUNDARY + 150.,
        )
        .await;
        let later = read(
            &reads,
            &venue,
            options(BOUNDARY, BOUNDARY, 1.),
            BOUNDARY + 150. + FORMING_HOLD_MS,
        )
        .await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&later), [(BOUNDARY, 2.)]);
    }

    #[tokio::test]
    async fn a_read_without_its_forming_bar_is_not_held() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        venue.opens_before.set(Some(BOUNDARY));
        let early = read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 2.),
            BOUNDARY + 20.,
        )
        .await;
        assert_eq!(bars(&early), [(BOUNDARY - MINUTE, 1.)]);
        venue.opens_before.set(None);
        let later = read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 2.),
            BOUNDARY + 400.,
        )
        .await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&later), [(BOUNDARY - MINUTE, 2.), (BOUNDARY, 2.)]);
    }

    #[tokio::test]
    async fn a_truncated_read_answers_only_its_own_request() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        // Which end a venue keeps under a short limit is its own choice, so
        // such a read is neither shared with nor held for a full one.
        let (short, full) = tokio::join!(
            read(
                &reads,
                &venue,
                options(BOUNDARY - MINUTE, BOUNDARY, 1.),
                BOUNDARY + 150.
            ),
            read(
                &reads,
                &venue,
                options(BOUNDARY - MINUTE, BOUNDARY, 2.),
                BOUNDARY + 150.
            ),
        );
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&short).len(), 2, "the fake venue ignores limit");
        assert_eq!(bars(&full).len(), 2);
        read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 1.),
            BOUNDARY + 300.,
        )
        .await;
        assert_eq!(venue.reads.get(), 3);
    }

    #[tokio::test]
    async fn a_failed_read_is_not_held() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        venue.fail_next.set(true);
        let range = options(BOUNDARY, BOUNDARY, 1.);
        let failed = reads
            .read(SERIES, &range, BOUNDARY + 150., || venue.fetch(&range))
            .await;
        assert_eq!(failed, Err("Too many visits".to_owned()));
        let retried = read(&reads, &venue, range.clone(), BOUNDARY + 300.).await;
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&retried), [(BOUNDARY, 2.)]);
    }

    #[tokio::test]
    async fn a_reader_past_the_close_never_joins_a_read_from_before_it() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        // The leader read while bar N formed. The follower's client sent a `to`
        // inside N just before the boundary, and its owner, already past the
        // close, would persist whatever it gets as N's final values.
        let range = options(BOUNDARY, BOUNDARY, 1.);
        let (leader, follower) = tokio::join!(
            read(&reads, &venue, range.clone(), BOUNDARY + MINUTE - 100.),
            read(&reads, &venue, range.clone(), BOUNDARY + MINUTE + 50.),
        );
        assert_eq!(venue.reads.get(), 2);
        assert_eq!(bars(&leader), [(BOUNDARY, 1.)]);
        assert_eq!(bars(&follower), [(BOUNDARY, 2.)], "read after the close");
    }

    #[tokio::test]
    async fn a_reader_past_a_week_or_month_close_never_joins_a_read_from_before_it() {
        // Monday 2025-11-24, and the November and December 2025 month starts (UTC).
        const WEEK_START: f64 = 1_763_942_400_000.;
        const WEEK: f64 = 7. * 86_400_000.;
        const NOVEMBER: f64 = 1_761_955_200_000.;
        const DECEMBER: f64 = 1_764_547_200_000.;
        for (interval, bar, close) in [
            ("1w", WEEK_START, WEEK_START + WEEK),
            ("1M", NOVEMBER, DECEMBER),
        ] {
            let (reads, venue) = (UpstreamReads::default(), Venue::default());
            let range = options_in(interval, bar, bar, 1.);
            let (_, follower) = tokio::join!(
                read(&reads, &venue, range.clone(), close - 100.),
                read(&reads, &venue, range.clone(), close + 50.),
            );
            assert_eq!(venue.reads.get(), 2, "{interval}");
            assert_eq!(bars(&follower), [(bar, 2.)], "{interval}");
        }
    }

    #[tokio::test]
    async fn a_held_read_never_answers_a_wider_or_different_range() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        read(
            &reads,
            &venue,
            options(BOUNDARY, BOUNDARY, 1.),
            BOUNDARY + 150.,
        )
        .await;
        let wider = read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 2.),
            BOUNDARY + 300.,
        )
        .await;
        assert_eq!(venue.reads.get(), 2, "the hold lacks the earlier bar");
        assert_eq!(bars(&wider), [(BOUNDARY - MINUTE, 2.), (BOUNDARY, 2.)]);
        read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY - MINUTE, 1.),
            BOUNDARY + 400.,
        )
        .await;
        assert_eq!(venue.reads.get(), 3, "a read not ending in the held bar");
    }

    #[tokio::test]
    async fn a_truncated_read_is_not_held_for_a_complete_one() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        read(
            &reads,
            &venue,
            options(BOUNDARY - MINUTE, BOUNDARY, 1.),
            BOUNDARY + 150.,
        )
        .await;
        read(
            &reads,
            &venue,
            options(BOUNDARY, BOUNDARY, 1.),
            BOUNDARY + 300.,
        )
        .await;
        assert_eq!(venue.reads.get(), 2);
    }

    #[tokio::test]
    async fn reads_of_other_intervals_or_ranges_do_not_share() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        let (minute, five, wider) = (
            options(BOUNDARY, BOUNDARY, 1.),
            options_in("5m", BOUNDARY, BOUNDARY, 1.),
            options(BOUNDARY - MINUTE, BOUNDARY, 2.),
        );
        let now = BOUNDARY + 150.;
        let _ = tokio::join!(
            read(&reads, &venue, minute, now),
            read(&reads, &venue, five, now),
            read(&reads, &venue, wider, now),
        );
        assert_eq!(venue.reads.get(), 3);
    }

    #[tokio::test]
    async fn expired_holds_are_dropped() {
        let (reads, venue) = (UpstreamReads::default(), Venue::default());
        let range = options(BOUNDARY, BOUNDARY, 1.);
        read(&reads, &venue, range.clone(), BOUNDARY + 150.).await;
        let later = BOUNDARY + 150. + FORMING_HOLD_MS;
        reads
            .read("bybit|ETHUSDT", &range, later, || venue.fetch(&range))
            .await
            .unwrap();
        assert_eq!(reads.held.borrow().len(), 1, "only the live hold remains");
    }
}
