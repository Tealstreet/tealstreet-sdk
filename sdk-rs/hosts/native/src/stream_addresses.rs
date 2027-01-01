//! Which address an account's sockets leave from. Hyperliquid streams at most so many accounts per
//! address, so a box spreads them over its proxies, which pass the connection through unopened.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Hyperliquid's refusal of one account more than it streams to an address.
const REFUSAL: &str = "Cannot track more than";
/// How long a refused address takes nobody new. Streams that ended may still count for a while.
const FULL_FOR: Duration = Duration::from_secs(5 * 60);
/// How long a proxy that could not be reached is passed over.
const UNREACHABLE_FOR: Duration = Duration::from_secs(30);

pub fn is_refusal(text: &str) -> bool {
    text.len() < 512 && text.contains(REFUSAL)
}

#[derive(Default)]
struct State {
    /// Each account streaming now: its address and how many sockets it has there.
    accounts: HashMap<String, (usize, usize)>,
    /// Until when an address takes nobody new.
    closed: Vec<Option<Instant>>,
    refusals: u64,
    warned: bool,
}

/// The addresses of one box. Without proxies everything leaves from the box itself, unlimited.
pub struct StreamAddresses {
    proxies: Vec<SocketAddr>,
    limit: usize,
    warn_at: usize,
    state: Mutex<State>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamAddressesHealth {
    /// Accounts streaming, each counted once.
    pub accounts: usize,
    /// Accounts per proxy; empty without proxies.
    pub per_proxy: Vec<usize>,
    /// Accounts the proxies can still take; `None` without proxies.
    pub free: Option<usize>,
    pub refusals: u64,
}

impl StreamAddresses {
    /// `limit` accounts per proxy; one address with `warn_at` of them logs a warning.
    pub fn new(proxies: Vec<SocketAddr>, limit: usize, warn_at: usize) -> Arc<Self> {
        let closed = vec![None; proxies.len().max(1)];
        Arc::new(Self {
            proxies,
            limit,
            warn_at,
            state: Mutex::new(State {
                closed,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn counts(&self, state: &State) -> Vec<usize> {
        let mut counts = vec![0; state.closed.len()];
        for (index, _) in state.accounts.values() {
            counts[*index] += 1;
        }
        counts
    }

    /// The address `account` streams from: the one it has, else the emptiest. With every address that
    /// has room closed, the one that opens first: an outage of the venue itself would close them all.
    /// `None` when all are full.
    pub(crate) fn take(self: &Arc<Self>, account: &str, now: Instant) -> Option<Lease> {
        let account = account.to_ascii_lowercase();
        let mut state = self.state();
        let index = match state.accounts.get_mut(&account) {
            Some((index, sockets)) => {
                *sockets += 1;
                *index
            }
            None => {
                let counts = self.counts(&state);
                let closed = |index: usize| state.closed[index].filter(|until| now < *until);
                let index = (0..counts.len())
                    .filter(|index| self.proxies.is_empty() || counts[*index] < self.limit)
                    .min_by_key(|index| (closed(*index), counts[*index]))?;
                state.accounts.insert(account.clone(), (index, 1));
                let most = counts[index] + 1;
                if most < self.warn_at {
                    state.warned = false;
                } else if !std::mem::replace(&mut state.warned, true) {
                    eprintln!(
                        "Hyperliquid streams: {most} accounts leave from one address (warning at {})",
                        self.warn_at
                    );
                }
                index
            }
        };
        drop(state);
        Some(Lease {
            addresses: self.clone(),
            account,
            index,
        })
    }

    pub fn health(&self) -> StreamAddressesHealth {
        let now = Instant::now();
        let state = self.state();
        let counts = self.counts(&state);
        let free = (!self.proxies.is_empty()).then(|| {
            (counts.iter().zip(&state.closed))
                .filter(|(_, closed)| closed.is_none_or(|until| now >= until))
                .map(|(count, _)| self.limit.saturating_sub(*count))
                .sum()
        });
        StreamAddressesHealth {
            accounts: state.accounts.len(),
            per_proxy: if free.is_some() { counts } else { Vec::new() },
            free,
            refusals: state.refusals,
        }
    }
}

/// One socket's place at its account's address, held while the socket lives.
pub(crate) struct Lease {
    addresses: Arc<StreamAddresses>,
    account: String,
    index: usize,
}

impl Lease {
    /// The proxy to dial; `None` dials the venue itself.
    pub(crate) fn proxy(&self) -> Option<SocketAddr> {
        self.addresses.proxies.get(self.index).copied()
    }

    /// Hyperliquid refused the account here. True when its next socket goes to another address.
    pub(crate) fn refused(&self, now: Instant) -> bool {
        self.addresses.state().refusals += 1;
        self.close(now, FULL_FOR)
    }

    /// The proxy did not answer.
    pub(crate) fn unreachable(&self, now: Instant) {
        self.close(now, UNREACHABLE_FOR);
    }

    /// Nobody new comes here for a while. The account itself leaves with its last socket: until then
    /// Hyperliquid counts it here, so its next socket comes here too.
    fn close(&self, now: Instant, pause: Duration) -> bool {
        if self.proxy().is_none() {
            return false;
        }
        let mut state = self.addresses.state();
        let until = now + pause;
        let closed = &mut state.closed[self.index];
        *closed = Some(closed.map_or(until, |before| before.max(until)));
        let counts = self.addresses.counts(&state);
        let alone = (state.accounts.get(&self.account)).is_none_or(|(_, sockets)| *sockets == 1);
        alone
            && (0..counts.len()).any(|index| {
                counts[index] < self.addresses.limit
                    && state.closed[index].is_none_or(|until| now >= until)
            })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.addresses.state();
        if let Some((_, sockets)) = state.accounts.get_mut(&self.account) {
            *sockets -= 1;
            if *sockets == 0 {
                state.accounts.remove(&self.account);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addresses(count: u8, limit: usize) -> Arc<StreamAddresses> {
        let proxies = (1..=count).map(|last| SocketAddr::from(([10, 0, 0, last], 8443)));
        StreamAddresses::new(proxies.collect(), limit, 10)
    }

    #[test]
    fn an_account_keeps_its_address_and_counts_once() {
        let pool = addresses(3, 2);
        let now = Instant::now();
        let first = pool.take("0xAB", now).unwrap();
        let _other = pool.take("0xcd", now).unwrap();
        let second = pool.take("0xab", now).unwrap();
        assert_eq!(first.proxy(), second.proxy());
        assert_eq!(pool.health().accounts, 2);
        assert_eq!(pool.health().free, Some(4));
        drop(first);
        assert_eq!(pool.health().accounts, 2, "one socket of it is left");
        drop(second);
        assert_eq!(pool.health().accounts, 1);
    }

    #[test]
    fn a_full_address_takes_nobody_new() {
        let pool = addresses(2, 2);
        let now = Instant::now();
        let held: Vec<_> = (0..4)
            .map(|n| pool.take(&n.to_string(), now).unwrap())
            .collect();
        assert_eq!(pool.health().per_proxy, [2, 2]);
        assert!(pool.take("new", now).is_none());
        let again = pool.take("3", now).unwrap();
        assert_eq!(again.proxy(), held[3].proxy(), "who is there may reconnect");
        drop((again, held));
        assert!(pool.take("new", now).is_some());
    }

    #[test]
    fn a_refused_account_tries_every_other_address_once() {
        let pool = addresses(3, 10);
        let now = Instant::now();
        let mut tried = std::collections::HashSet::new();
        for left in [true, true, false] {
            let lease = pool.take("a", now).unwrap();
            assert!(tried.insert(lease.proxy()));
            assert_eq!(lease.refused(now), left);
        }
        assert_eq!(pool.health().refusals, 3);
    }

    #[test]
    fn with_every_address_closed_the_one_that_opens_first_is_tried() {
        let pool = addresses(3, 1);
        let now = Instant::now();
        let second = Duration::from_secs(1);
        let held: Vec<_> = (0..3)
            .map(|n| {
                let lease = pool.take(&n.to_string(), now).unwrap();
                lease.unreachable(now + second * (3 - n));
                lease
            })
            .collect();
        assert!(pool.take("new", now).is_none(), "full is full");
        let (first, last) = (held[0].proxy(), held[2].proxy());
        drop(held);
        let new = pool.take("new", now).unwrap();
        assert_eq!(new.proxy(), last);
        assert_ne!(pool.take("newer", now).unwrap().proxy(), first);
    }

    #[test]
    fn an_account_with_another_socket_open_stays_counted_and_stays_there() {
        for refused in [false, true] {
            let pool = addresses(2, 1);
            let now = Instant::now();
            let perps = pool.take("0xa", now).unwrap();
            let spot = pool.take("0xa", now).unwrap();
            if refused {
                assert!(!spot.refused(now), "it has no other address to go to");
            } else {
                spot.unreachable(now);
            }
            drop(spot);
            assert_eq!(pool.health().per_proxy, [1, 0]);
            let again = pool.take("0xa", now).unwrap();
            assert_eq!(again.proxy(), perps.proxy());
            let other = pool.take("0xb", now).unwrap();
            assert_ne!(other.proxy(), perps.proxy());
            assert!(pool.take("0xc", now).is_none(), "both are taken");
            drop((perps, again));
            assert_eq!(pool.health().per_proxy, [0, 1]);
        }
    }

    #[test]
    fn a_proxy_that_restarts_is_passed_over_for_a_moment() {
        let pool = addresses(2, 10);
        let now = Instant::now();
        let lease = pool.take("a", now).unwrap();
        let gone = lease.proxy();
        lease.unreachable(now);
        drop(lease);
        let next = pool.take("a", now).unwrap();
        assert_ne!(next.proxy(), gone);
        let _held = pool.take("b", now).unwrap();
        assert_ne!(_held.proxy(), gone);
        assert_eq!(
            pool.take("c", now + UNREACHABLE_FOR).unwrap().proxy(),
            gone,
            "back once it answers"
        );
    }

    #[test]
    fn without_proxies_everything_dials_directly_and_is_only_counted() {
        let pool = StreamAddresses::new(vec![], 10, 10);
        let now = Instant::now();
        let held: Vec<_> = (0..30)
            .map(|n| pool.take(&n.to_string(), now).unwrap())
            .collect();
        assert!(held.iter().all(|lease| lease.proxy().is_none()));
        assert!(!held[0].refused(now));
        let health = pool.health();
        assert_eq!((health.accounts, health.free), (30, None));
        assert!(health.per_proxy.is_empty());
    }
}
