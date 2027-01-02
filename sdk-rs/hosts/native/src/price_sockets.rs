//! Whether the exchange sockets that bring an account's prices are up. An algo asks before it
//! prices an order: a price that stopped moving looks the same in the store on a quiet coin and
//! on a dead connection (TEAL-1577). Which prices an ended socket takes with it is the engine's:
//! `Store::quotes_ended`.
use safe_cex_engine::SocketId;
use safe_cex_engine::price_state::PriceState;
use std::collections::HashMap;

/// Longer than any exchange lets pass between two heartbeats of a connection with nothing to
/// bring: the slowest, Derive and Crypto.com, take 30 s. Most adapters end a silent one sooner.
const SILENT_MS: u64 = 45_000;
/// Prices an account starts with are read beside its first connect; past this they are not.
const LATE_START_MS: u64 = 30_000;

#[derive(Debug, Default)]
struct Heard {
    /// When it last brought anything.
    at: Option<u64>,
    /// Its silence was told (`gone_silent`), and it has brought nothing since.
    silent: bool,
}

#[derive(Debug, Default)]
pub struct PriceSockets {
    sockets: HashMap<SocketId, Heard>,
    first_try: Option<u64>,
    any_heard: bool,
}

impl PriceSockets {
    pub(crate) fn connecting(&mut self, socket: SocketId, now: u64) {
        self.sockets.insert(socket, Heard::default());
        self.first_try.get_or_insert(now);
    }

    /// True when prices read before this are too old: the first connection took long.
    pub(crate) fn received(&mut self, socket: SocketId, now: u64) -> bool {
        let Some(heard) = self.sockets.get_mut(&socket) else {
            return false;
        };
        *heard = Heard {
            at: Some(now),
            silent: false,
        };
        !std::mem::replace(&mut self.any_heard, true)
            && (self.first_try).is_some_and(|at| now.saturating_sub(at) >= LATE_START_MS)
    }

    /// True when the socket had brought something, so its prices end with it.
    pub(crate) fn closed(&mut self, socket: SocketId) -> bool {
        (self.sockets.remove(&socket)).is_some_and(|heard| heard.at.is_some())
    }

    /// The sockets that fell silent since the last call, each told once per silence. Only their own
    /// coins are affected: one on a connection that still brings something is a quiet market.
    pub(crate) fn gone_silent(&mut self, now: u64) -> Vec<SocketId> {
        let over = |heard: &Heard| {
            !heard.silent && (heard.at).is_some_and(|at| now.saturating_sub(at) >= SILENT_MS)
        };
        (self.sockets.iter_mut())
            .filter(|(_, heard)| over(heard))
            .map(|(socket, heard)| {
                heard.silent = true;
                *socket
            })
            .collect()
    }

    pub fn state(&self) -> PriceState {
        if !self.any_heard && !self.sockets.is_empty() {
            PriceState::Down
        } else {
            PriceState::Up
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: SocketId = SocketId(1);
    const B: SocketId = SocketId(2);
    use PriceState::{Down, Up};

    #[test]
    fn only_a_socket_that_was_heard_takes_prices_with_it() {
        let mut sockets = PriceSockets::default();
        assert_eq!(sockets.state(), Up, "prices read without a socket");
        sockets.connecting(A, 0);
        assert_eq!(sockets.state(), Down, "nothing has come yet");
        assert!(!sockets.closed(A), "a try that failed");
        sockets.connecting(B, 2_000);
        assert!(!sockets.received(B, 3_000));
        assert_eq!(sockets.state(), Up);
        assert!(sockets.closed(B));
        assert!(!sockets.closed(B), "once");
    }

    #[test]
    fn a_first_connection_that_took_long_trusts_no_earlier_price() {
        let mut sockets = PriceSockets::default();
        sockets.connecting(A, 1_000);
        sockets.closed(A);
        sockets.connecting(B, 40_000);
        assert!(sockets.received(B, 41_000));
        assert!(!sockets.received(B, 90_000), "only the first");
    }

    #[test]
    fn a_silent_socket_is_told_once_and_only_itself() {
        let mut sockets = PriceSockets::default();
        for socket in [A, B] {
            sockets.connecting(socket, 0);
            sockets.received(socket, 0);
        }
        for beat in 1..10 {
            let now = beat * 31_000;
            assert!(sockets.gone_silent(now).is_empty(), "a beat every 31 s");
            sockets.received(A, now);
            sockets.received(B, now);
        }
        let last = 9 * 31_000;
        sockets.received(A, last + SILENT_MS);
        assert!(sockets.gone_silent(last + SILENT_MS - 1).is_empty());
        assert_eq!(sockets.gone_silent(last + SILENT_MS), [B]);
        assert!(sockets.gone_silent(last + SILENT_MS + 1).is_empty(), "once");
        assert_eq!(sockets.state(), Up, "the others' prices stand");
        sockets.received(B, last + 2 * SILENT_MS);
        sockets.received(A, last + 3 * SILENT_MS);
        assert_eq!(sockets.gone_silent(last + 3 * SILENT_MS), [B], "again");
    }
}
