//! Per-channel socket state, as the WASM host's `socketHealth()` keeps it, so a
//! native server can report `store.socketHealth` like the browser engine does.
use crate::price_sockets::PriceSockets;
use crate::socket_load::{AccountLoad, SocketLoad, SocketUse};
use safe_cex_engine::store::QuoteSource;
use safe_cex_engine::{SocketChannel, SocketId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Rust venues reconnect after up to a minute of silence (`RUST_SOCKET_STALE_MS`).
pub const SOCKET_STALE_MS: u64 = 60_000;

/// One channel's counters (`EngineSocketStats`); times are wall-clock milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketStats {
    pub open: u32,
    pub initialized: u32,
    pub last_received: u64,
    pub last_close_code: Option<u16>,
    pub last_close_at: u64,
    pub closes: u32,
    pub close_streak: u32,
    /// Open transports lost, including host closes without a venue close code.
    pub disconnects: u32,
}

impl SocketStats {
    fn initialized(&self) -> bool {
        self.initialized > 0
    }

    /// As `RustSocketHandle.isHealthy`.
    fn healthy(&self, now: u64) -> bool {
        self.open > 0
            && self.last_received > 0
            && now.saturating_sub(self.last_received) < SOCKET_STALE_MS
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketHealth {
    pub public: SocketStats,
    pub business: SocketStats,
    pub private: SocketStats,
}

/// `store.socketHealth` keeps the public aggregate and also reports Business
/// separately for consumers of its order updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketSummary {
    pub public_healthy: bool,
    pub private_healthy: bool,
    pub public_initialized: bool,
    pub private_initialized: bool,
    pub business_initialized: bool,
    pub business_disconnect_count: u32,
    pub public_last_message: Option<u64>,
    pub private_last_message: Option<u64>,
    pub public: SocketDiagnostics,
    pub private: SocketDiagnostics,
}

/// `summarizeSocketDiagnostics`: the most recent close and the summed counters.
/// Engine venues own their backoff, so a reconnect is never paused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketDiagnostics {
    pub close_code: Option<u16>,
    pub close_count_total: u32,
    pub close_streak: u32,
}

impl SocketDiagnostics {
    fn of(channels: &[&SocketStats]) -> Self {
        let latest = channels
            .iter()
            .filter(|stats| stats.last_close_code.is_some())
            .max_by_key(|stats| stats.last_close_at);
        Self {
            close_code: latest.and_then(|stats| stats.last_close_code),
            close_count_total: channels.iter().map(|stats| stats.closes).sum(),
            close_streak: channels.iter().map(|stats| stats.close_streak).sum(),
        }
    }
}

impl SocketHealth {
    pub fn summary(&self, now: u64) -> SocketSummary {
        let public: Vec<&SocketStats> = [&self.public, &self.business]
            .into_iter()
            .filter(|stats| stats.initialized())
            .collect();
        let private = self.private.initialized().then_some(&self.private);
        let last = |stats: &[&SocketStats]| {
            stats
                .iter()
                .map(|stats| stats.last_received)
                .max()
                .filter(|last| *last > 0)
        };
        SocketSummary {
            public_healthy: public.is_empty() || public.iter().any(|stats| stats.healthy(now)),
            private_healthy: private.is_none_or(|stats| stats.healthy(now)),
            public_initialized: !public.is_empty(),
            private_initialized: private.is_some(),
            business_initialized: self.business.initialized(),
            business_disconnect_count: self.business.disconnects,
            public_last_message: last(&public),
            private_last_message: last(private.as_slice()),
            public: SocketDiagnostics::of(&[&self.public, &self.business]),
            private: SocketDiagnostics::of(&[&self.private]),
        }
    }
}

#[derive(Clone)]
struct Record {
    channel: SocketChannel,
    public_topics: bool,
    open: bool,
    initialized: bool,
}

impl Record {
    fn socket_use(&self) -> SocketUse {
        SocketUse::of(&self.channel, self.public_topics)
    }
}

/// Host-side tracker; the shared cell is what account handles read.
#[derive(Default)]
pub(crate) struct SocketTracker {
    records: HashMap<SocketId, Record>,
    shared: Arc<Mutex<SocketHealth>>,
    prices: Arc<Mutex<PriceSockets>>,
    load: Option<AccountLoad>,
}

fn wall_ms() -> u64 {
    crate::now_ms() as u64
}

impl SocketTracker {
    pub(crate) fn cell(&self) -> Arc<Mutex<SocketHealth>> {
        self.shared.clone()
    }

    /// Counts this account in `load` from here on; set before its first socket.
    pub(crate) fn count_in(&mut self, load: Arc<SocketLoad>) {
        self.load = Some(AccountLoad::new(load));
    }

    pub(crate) fn prices(&self) -> Arc<Mutex<PriceSockets>> {
        self.prices.clone()
    }

    /// False for a socket that brings no prices.
    fn with_prices(&self, record: &Record, update: impl FnOnce(&mut PriceSockets) -> bool) -> bool {
        (record.public_topics || record.channel == SocketChannel::Public)
            && update(&mut (self.prices.lock()).unwrap_or_else(|error| error.into_inner()))
    }

    fn with(&self, record: &Record, mut update: impl FnMut(&mut SocketStats)) {
        let mut health = self
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        update(match record.channel {
            SocketChannel::Public => &mut health.public,
            SocketChannel::Business => &mut health.business,
            SocketChannel::Private => &mut health.private,
        });
        if record.public_topics && record.channel != SocketChannel::Public {
            update(&mut health.public);
        }
    }

    pub(crate) fn connecting(
        &mut self,
        socket: SocketId,
        channel: Option<SocketChannel>,
        public_topics: bool,
    ) {
        self.closed(socket, None);
        let record = Record {
            channel: channel.unwrap_or(SocketChannel::Public),
            public_topics,
            open: false,
            initialized: false,
        };
        self.with_prices(&record, |prices| {
            prices.connecting(socket, wall_ms());
            false
        });
        self.records.insert(socket, record);
    }

    pub(crate) fn opened(&mut self, socket: SocketId) {
        let Some(record) = self.records.get_mut(&socket).filter(|record| !record.open) else {
            return;
        };
        record.open = true;
        let record = record.clone();
        self.with(&record, |stats| stats.open += 1);
        if let Some(load) = &mut self.load {
            load.opened(record.socket_use());
        }
    }

    /// A frame can still wait in the host's queue when its socket is closed from our side.
    pub(crate) fn quote_source(&self, socket: SocketId) -> QuoteSource {
        if self.records.contains_key(&socket) {
            QuoteSource::Socket(socket)
        } else {
            QuoteSource::Ended
        }
    }

    /// Price sockets that went silent since the last call; their prices end like a closed one's.
    pub(crate) fn gone_silent(&self) -> Vec<SocketId> {
        (self.prices.lock())
            .unwrap_or_else(|error| error.into_inner())
            .gone_silent(wall_ms())
    }

    /// One write per frame; the first frame after open marks the socket initialized. True when
    /// the prices read before it are too old (`PriceSockets::received`).
    pub(crate) fn received(&mut self, socket: SocketId, bytes: usize) -> bool {
        let Some(record) = self.records.get_mut(&socket) else {
            return false;
        };
        let first = record.open && !record.initialized;
        record.initialized |= first;
        let record = record.clone();
        let now = wall_ms();
        let late = self.with_prices(&record, |prices| prices.received(socket, now));
        self.with(&record, |stats| {
            stats.last_received = now;
            if first {
                stats.initialized += 1;
                stats.close_streak = 0;
            }
        });
        if let Some(load) = &self.load {
            load.received(record.socket_use(), bytes);
        }
        late
    }

    /// `code` is `None` for a socket the host closed without a venue close code. True when it had
    /// brought prices, which end with it.
    pub(crate) fn closed(&mut self, socket: SocketId, code: Option<u16>) -> bool {
        let Some(record) = self.records.remove(&socket) else {
            return false;
        };
        let now = wall_ms();
        let ended = self.with_prices(&record, |prices| prices.closed(socket));
        self.with(&record, |stats| {
            stats.open -= u32::from(record.open);
            stats.initialized -= u32::from(record.initialized);
            stats.disconnects = stats.disconnects.saturating_add(u32::from(record.open));
            if let Some(code) = code {
                stats.last_close_code = Some(code);
                stats.last_close_at = now;
                stats.closes += 1;
                stats.close_streak += 1;
            }
        });
        if let Some(load) = self.load.as_mut().filter(|_| record.open) {
            load.closed(record.socket_use());
        }
        ended
    }

    pub(crate) fn clear(&mut self) {
        let sockets: Vec<SocketId> = self.records.keys().copied().collect();
        for socket in sockets {
            self.closed(socket, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_socket_initializes_on_its_first_frame_after_open() {
        let mut tracker = SocketTracker::default();
        let cell = tracker.cell();
        let summary = || cell.lock().unwrap().summary(wall_ms());
        assert!(!summary().private_initialized && summary().private_healthy);
        tracker.connecting(SocketId(1), Some(SocketChannel::Private), false);
        tracker.received(SocketId(1), 1);
        assert!(
            !summary().private_initialized,
            "a frame before open does not count"
        );
        tracker.opened(SocketId(1));
        tracker.received(SocketId(1), 1);
        let after = summary();
        assert!(after.private_initialized && after.private_healthy);
        assert!(after.private_last_message.is_some());
        assert!(!after.public_initialized && after.public_healthy);
        tracker.closed(SocketId(1), Some(1006));
        let closed = cell.lock().unwrap().private;
        assert_eq!((closed.open, closed.initialized, closed.closes), (0, 0, 1));
        assert_eq!(closed.last_close_code, Some(1006));
        assert!(!summary().private_initialized);
    }

    #[test]
    fn a_frame_of_a_closed_socket_brings_no_current_price() {
        let mut tracker = SocketTracker::default();
        let socket = SocketId(1);
        tracker.connecting(socket, Some(SocketChannel::Public), false);
        tracker.opened(socket);
        tracker.received(socket, 1);
        assert_eq!(tracker.quote_source(socket), QuoteSource::Socket(socket));
        assert!(tracker.closed(socket, None), "our side closed it");
        tracker.received(socket, 1);
        assert_eq!(tracker.quote_source(socket), QuoteSource::Ended);
    }

    #[test]
    fn a_silent_initialized_socket_turns_unhealthy() {
        let health = SocketHealth {
            private: SocketStats {
                open: 1,
                initialized: 1,
                last_received: 1_000,
                ..SocketStats::default()
            },
            business: SocketStats {
                open: 1,
                initialized: 1,
                last_received: 1_000,
                ..SocketStats::default()
            },
            ..SocketHealth::default()
        };
        let fresh = health.summary(1_000 + SOCKET_STALE_MS - 1);
        assert!(fresh.private_healthy && fresh.public_healthy && fresh.public_initialized);
        let stale = health.summary(1_000 + SOCKET_STALE_MS);
        assert!(stale.private_initialized && !stale.private_healthy && !stale.public_healthy);
    }

    #[test]
    fn business_only_disconnects_have_their_own_summary() {
        let mut tracker = SocketTracker::default();
        let cell = tracker.cell();
        let summary = || cell.lock().unwrap().summary(wall_ms());
        let connect = |tracker: &mut SocketTracker, id, channel| {
            tracker.connecting(id, Some(channel), false);
            tracker.opened(id);
            tracker.received(id, 1);
        };
        let private = SocketId(1);
        let business = SocketId(2);
        connect(&mut tracker, private, SocketChannel::Private);
        connect(&mut tracker, SocketId(3), SocketChannel::Public);
        connect(&mut tracker, business, SocketChannel::Business);
        let up = summary();
        assert!(up.public_initialized && up.private_initialized && up.business_initialized);
        assert_eq!(up.business_disconnect_count, 0);

        tracker.closed(business, None);
        let down = summary();
        assert!(down.public_initialized && down.private_initialized && !down.business_initialized);
        assert_eq!(down.business_disconnect_count, 1);
        assert_eq!(down.public.close_count_total, 0);

        connect(&mut tracker, SocketId(4), SocketChannel::Business);
        let back = summary();
        assert!(back.business_initialized);
        assert_eq!(back.business_disconnect_count, 1);
    }

    #[test]
    fn diagnostics_take_the_latest_close_and_sum_the_counters() {
        let closed = |code, at, closes, streak| SocketStats {
            last_close_code: Some(code),
            last_close_at: at,
            closes,
            close_streak: streak,
            ..SocketStats::default()
        };
        let health = SocketHealth {
            public: closed(1006, 10, 2, 1),
            business: closed(1000, 20, 3, 0),
            private: SocketStats::default(),
        };
        let summary = health.summary(30);
        assert_eq!(
            summary.public,
            SocketDiagnostics {
                close_code: Some(1000),
                close_count_total: 5,
                close_streak: 1,
            }
        );
        assert_eq!(summary.private, SocketDiagnostics::default());
    }

    #[test]
    fn host_closes_and_clears_drop_live_counts_without_a_close_code() {
        let mut tracker = SocketTracker::default();
        let cell = tracker.cell();
        tracker.connecting(SocketId(1), None, false);
        tracker.opened(SocketId(1));
        tracker.received(SocketId(1), 1);
        tracker.clear();
        let public = cell.lock().unwrap().public;
        assert_eq!((public.open, public.initialized, public.closes), (0, 0, 0));
    }

    #[test]
    fn mixed_socket_lifecycle_updates_both_channels_once() {
        let mut tracker = SocketTracker::default();
        let cell = tracker.cell();
        tracker.connecting(SocketId(1), Some(SocketChannel::Private), true);
        tracker.opened(SocketId(1));
        tracker.opened(SocketId(1));
        tracker.received(SocketId(1), 1);
        tracker.received(SocketId(1), 1);
        let health = *cell.lock().unwrap();
        assert_eq!((health.public.open, health.private.open), (1, 1));
        assert_eq!(
            (health.public.initialized, health.private.initialized),
            (1, 1)
        );
        assert_eq!(health.public.last_received, health.private.last_received);

        tracker.closed(SocketId(1), Some(1006));
        tracker.closed(SocketId(1), Some(1006));
        let health = *cell.lock().unwrap();
        assert_eq!((health.public.open, health.private.open), (0, 0));
        assert_eq!(
            (health.public.initialized, health.private.initialized),
            (0, 0)
        );
        assert_eq!((health.public.closes, health.private.closes), (1, 1));
        assert_eq!(health.public.last_close_at, health.private.last_close_at);

        tracker.connecting(SocketId(1), Some(SocketChannel::Private), true);
        tracker.opened(SocketId(1));
        tracker.received(SocketId(1), 1);
        tracker.clear();
        let health = *cell.lock().unwrap();
        assert_eq!((health.public.open, health.private.open), (0, 0));
        assert_eq!(
            (health.public.initialized, health.private.initialized),
            (0, 0)
        );
        assert_eq!((health.public.closes, health.private.closes), (1, 1));
    }

    #[test]
    fn a_public_only_socket_is_not_double_counted() {
        let mut tracker = SocketTracker::default();
        let cell = tracker.cell();
        tracker.connecting(SocketId(1), None, true);
        tracker.opened(SocketId(1));
        tracker.received(SocketId(1), 1);
        let health = *cell.lock().unwrap();
        assert_eq!((health.public.open, health.public.initialized), (1, 1));
        assert_eq!(health.private, SocketStats::default());
    }

    #[test]
    fn a_load_counts_sockets_and_bytes_by_use_and_forgets_an_ended_account() {
        let load = Arc::new(SocketLoad::default());
        let (mut first, mut second) = (SocketTracker::default(), SocketTracker::default());
        for tracker in [&mut first, &mut second] {
            tracker.count_in(load.clone());
            tracker.connecting(SocketId(1), Some(SocketChannel::Public), false);
            tracker.opened(SocketId(1));
            tracker.opened(SocketId(1));
            tracker.received(SocketId(1), 40);
        }
        first.connecting(SocketId(2), Some(SocketChannel::Private), true);
        assert_eq!(load.open(SocketUse::Mixed), 0, "connecting is not open");
        first.opened(SocketId(2));
        first.received(SocketId(2), 7);
        assert_eq!(load.accounts(), 2);
        assert_eq!(load.open(SocketUse::Public), 2);
        assert_eq!(load.open(SocketUse::Mixed), 1);
        assert_eq!(load.open(SocketUse::Private), 0);
        assert_eq!(load.received(SocketUse::Public), 80);
        assert_eq!(load.received(SocketUse::Mixed), 7);

        first.closed(SocketId(1), Some(1006));
        first.closed(SocketId(1), Some(1006));
        assert_eq!(load.open(SocketUse::Public), 1);
        // Dropped with a socket still open, as a crashed account is.
        drop(first);
        drop(second);
        assert_eq!(load.accounts(), 0);
        assert_eq!(load.open(SocketUse::Public), 0);
        assert_eq!(load.open(SocketUse::Mixed), 0);
        assert_eq!(load.received(SocketUse::Public), 80, "received is a total");
    }
}
