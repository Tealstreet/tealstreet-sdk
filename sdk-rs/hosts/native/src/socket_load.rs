//! What the accounts on one exchange cost a server: how many there are, the exchange
//! sockets they hold open and the bytes those received. Counts only, never an identity.
use safe_cex_engine::SocketChannel;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// `Mixed` is a private socket that carries the public topics too: no public feed
/// shared between accounts can close it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketUse {
    Public,
    Business,
    Private,
    Mixed,
}

impl SocketUse {
    pub(crate) fn of(channel: &SocketChannel, public_topics: bool) -> Self {
        match channel {
            SocketChannel::Public => Self::Public,
            SocketChannel::Business => Self::Business,
            SocketChannel::Private if public_topics => Self::Mixed,
            SocketChannel::Private => Self::Private,
        }
    }
}

#[derive(Debug, Default)]
struct Use {
    open: AtomicUsize,
    received: AtomicU64,
}

/// Shared by every account it counts; read from any thread.
#[derive(Debug, Default)]
pub struct SocketLoad {
    accounts: AtomicUsize,
    uses: [Use; 4],
}

impl SocketLoad {
    pub fn accounts(&self) -> usize {
        self.accounts.load(Ordering::Relaxed)
    }

    /// Sockets open now.
    pub fn open(&self, socket: SocketUse) -> usize {
        self.uses[socket as usize].open.load(Ordering::Relaxed)
    }

    /// Message bytes received since the process began, after TLS and decompression.
    pub fn received(&self, socket: SocketUse) -> u64 {
        self.uses[socket as usize].received.load(Ordering::Relaxed)
    }
}

/// One account's share, given back when the account ends however it ends.
pub(crate) struct AccountLoad {
    load: Arc<SocketLoad>,
    open: [usize; 4],
}

impl AccountLoad {
    pub(crate) fn new(load: Arc<SocketLoad>) -> Self {
        load.accounts.fetch_add(1, Ordering::Relaxed);
        Self { load, open: [0; 4] }
    }

    pub(crate) fn opened(&mut self, socket: SocketUse) {
        self.open[socket as usize] += 1;
        self.load.uses[socket as usize]
            .open
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn received(&self, socket: SocketUse, bytes: usize) {
        self.load.uses[socket as usize]
            .received
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(crate) fn closed(&mut self, socket: SocketUse) {
        self.open[socket as usize] -= 1;
        self.load.uses[socket as usize]
            .open
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for AccountLoad {
    fn drop(&mut self) {
        for (held, counted) in self.open.iter().zip(&self.load.uses) {
            counted.open.fetch_sub(*held, Ordering::Relaxed);
        }
        self.load.accounts.fetch_sub(1, Ordering::Relaxed);
    }
}
