//! Whether the exchange sockets that bring an account's prices are up. An algo asks before it
//! prices an order: a price that stopped moving looks the same in the store on a quiet coin and
//! on a dead connection (TEAL-1577).
use safe_cex_engine::SocketId;
use std::collections::HashMap;

/// Exchanges send a heartbeat or a price well within this.
const SILENT_MS: u64 = 30_000;
/// A lost socket nobody tries to replace for this long was let go on purpose: reconnects are at
/// most two minutes apart.
const LET_GO_MS: u64 = 180_000;

/// What the connections say about the prices an account holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PriceState {
    /// All are up. A price from before `since` came over a connection that has ended: its symbol
    /// has no current price until the new one brings it. -inf while none has ended.
    Up { since: f64 },
    /// One that brought prices is gone or silent, or none has brought anything yet.
    Down,
}

#[derive(Debug, Default)]
pub struct PriceSockets {
    /// Each socket, with when it last brought anything.
    sockets: HashMap<SocketId, Option<u64>>,
    /// Sockets that worked, ended, and have no working replacement yet.
    lost: usize,
    last_try: u64,
    first_try: Option<u64>,
    any_heard: bool,
    /// Prices from before this are not trusted.
    gap: Option<u64>,
}

impl PriceSockets {
    pub(crate) fn connecting(&mut self, socket: SocketId, now: u64) {
        self.sockets.insert(socket, None);
        self.last_try = now;
        self.first_try.get_or_insert(now);
    }

    pub(crate) fn received(&mut self, socket: SocketId, now: u64) {
        let Some(heard) = self.sockets.get_mut(&socket) else {
            return;
        };
        if heard.replace(now).is_some() {
            return;
        }
        self.lost = self.lost.saturating_sub(1);
        // The prices an account starts with are read beside its first connect, not long before.
        if !std::mem::replace(&mut self.any_heard, true)
            && (self.first_try).is_some_and(|at| now.saturating_sub(at) >= SILENT_MS)
        {
            self.gap = Some(now);
        }
    }

    pub(crate) fn closed(&mut self, socket: SocketId, now: u64) {
        if let Some(heard) = self.sockets.remove(&socket) {
            self.last_try = now;
            if heard.is_some() {
                self.lost += 1;
                // A price of this same millisecond came before the end.
                self.gap = Some(now + 1);
            }
        }
    }

    pub fn state(&self, now: u64) -> PriceState {
        let let_go = now.saturating_sub(self.last_try) >= LET_GO_MS;
        let silent = (self.sockets.values().flatten())
            .any(|heard| now.saturating_sub(*heard) >= SILENT_MS);
        let unheard = !self.any_heard && !self.sockets.is_empty();
        if silent || unheard || self.lost > 0 && !let_go {
            return PriceState::Down;
        }
        let gap = self.gap.filter(|_| self.lost == 0);
        PriceState::Up {
            since: gap.map_or(f64::NEG_INFINITY, |at| at as f64),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: SocketId = SocketId(1);
    const B: SocketId = SocketId(2);
    const C: SocketId = SocketId(3);
    const UP: PriceState = PriceState::Up {
        since: f64::NEG_INFINITY,
    };
    const DOWN: PriceState = PriceState::Down;

    fn two_heard() -> PriceSockets {
        let mut sockets = PriceSockets::default();
        for socket in [A, B] {
            sockets.connecting(socket, 0);
            sockets.received(socket, 0);
        }
        sockets
    }

    #[test]
    fn a_replacement_brings_back_only_the_prices_it_carries() {
        let mut sockets = PriceSockets::default();
        assert_eq!(sockets.state(0), UP, "prices read without a socket");
        sockets.connecting(A, 0);
        assert_eq!(sockets.state(1), DOWN, "nothing has come yet");
        sockets.received(A, 10);
        assert_eq!(sockets.state(20), UP);
        sockets.closed(A, 30);
        assert_eq!(sockets.state(30), DOWN);
        // A try that fails, then one that opens and is heard.
        sockets.connecting(B, 2_000);
        sockets.closed(B, 12_000);
        sockets.connecting(C, 20_000);
        assert_eq!(sockets.state(20_500), DOWN);
        sockets.received(C, 21_000);
        assert_eq!(sockets.state(21_000), PriceState::Up { since: 31.0 });
    }

    #[test]
    fn a_first_connection_that_took_long_trusts_no_earlier_price() {
        let mut sockets = PriceSockets::default();
        sockets.connecting(A, 1_000);
        sockets.closed(A, 11_000);
        sockets.connecting(B, 40_000);
        sockets.received(B, 41_000);
        assert_eq!(sockets.state(41_000), PriceState::Up { since: 41_000.0 });
    }

    #[test]
    fn a_healthy_socket_does_not_hide_a_lost_or_silent_one() {
        let mut sockets = two_heard();
        sockets.received(A, SILENT_MS);
        assert_eq!(sockets.state(SILENT_MS), DOWN, "B is silent");
        sockets.received(B, SILENT_MS);
        assert_eq!(sockets.state(SILENT_MS), UP, "the same connection goes on");
        sockets.closed(B, SILENT_MS);
        assert_eq!(sockets.state(SILENT_MS), DOWN);
    }

    #[test]
    fn a_socket_let_go_on_purpose_is_not_down_for_good() {
        let mut sockets = two_heard();
        sockets.closed(B, 1_000);
        sockets.received(A, 1_000 + LET_GO_MS - 1);
        assert_eq!(sockets.state(1_000 + LET_GO_MS - 1), DOWN);
        assert_eq!(sockets.state(1_000 + LET_GO_MS), UP);
    }
}
