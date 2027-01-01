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

#[derive(Debug, Default)]
pub struct PriceSockets {
    /// Each socket, with when it last brought anything.
    sockets: HashMap<SocketId, Option<u64>>,
    /// Sockets that worked, ended, and have no working replacement yet.
    lost: usize,
    last_try: u64,
}

impl PriceSockets {
    pub(crate) fn connecting(&mut self, socket: SocketId, now: u64) {
        self.sockets.insert(socket, None);
        self.last_try = now;
    }

    pub(crate) fn received(&mut self, socket: SocketId, now: u64) {
        if let Some(heard) = self.sockets.get_mut(&socket)
            && heard.replace(now).is_none()
        {
            self.lost = self.lost.saturating_sub(1);
        }
    }

    pub(crate) fn closed(&mut self, socket: SocketId, now: u64) {
        if let Some(heard) = self.sockets.remove(&socket) {
            self.lost += usize::from(heard.is_some());
            self.last_try = now;
        }
    }

    /// Some socket that brought prices is gone or silent. Which symbols it carried is not known.
    pub fn down(&self, now: u64) -> bool {
        let lost = self.lost > 0 && now.saturating_sub(self.last_try) < LET_GO_MS;
        lost || (self.sockets.values().flatten())
            .any(|heard| now.saturating_sub(*heard) >= SILENT_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: SocketId = SocketId(1);
    const B: SocketId = SocketId(2);
    const C: SocketId = SocketId(3);

    #[test]
    fn a_lost_socket_is_down_until_its_replacement_brings_something() {
        let mut sockets = PriceSockets::default();
        assert!(!sockets.down(0), "prices read without a socket are not down");
        sockets.connecting(A, 0);
        assert!(!sockets.down(1), "a first connect has lost nothing");
        sockets.received(A, 10);
        assert!(!sockets.down(20));
        sockets.closed(A, 30);
        assert!(sockets.down(30));
        // A try that fails, then one that opens and is heard.
        sockets.connecting(B, 2_000);
        sockets.closed(B, 12_000);
        sockets.connecting(C, 20_000);
        assert!(sockets.down(20_500));
        sockets.received(C, 21_000);
        assert!(!sockets.down(21_000));
    }

    #[test]
    fn a_healthy_socket_does_not_hide_a_lost_or_silent_one() {
        let mut sockets = PriceSockets::default();
        for socket in [A, B] {
            sockets.connecting(socket, 0);
            sockets.received(socket, 0);
        }
        sockets.received(A, SILENT_MS);
        assert!(sockets.down(SILENT_MS), "B is silent");
        sockets.received(B, SILENT_MS);
        assert!(!sockets.down(SILENT_MS));
        sockets.closed(B, SILENT_MS);
        assert!(sockets.down(SILENT_MS));
    }

    #[test]
    fn a_socket_let_go_on_purpose_is_not_down_for_good() {
        let mut sockets = PriceSockets::default();
        for socket in [A, B] {
            sockets.connecting(socket, 0);
            sockets.received(socket, 0);
        }
        sockets.closed(B, 1_000);
        sockets.received(A, 1_000 + LET_GO_MS - 1);
        assert!(sockets.down(1_000 + LET_GO_MS - 1));
        assert!(!sockets.down(1_000 + LET_GO_MS));
    }
}
