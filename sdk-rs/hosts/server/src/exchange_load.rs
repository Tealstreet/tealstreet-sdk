//! What each exchange's accounts cost this box: accounts, open exchange sockets and
//! bytes received, with the public-only engines apart. Counts only, never an identity.
use crate::accounts::now_ms;
use safe_cex_native::{SocketLoad, SocketUse};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct ExchangeLoad(Mutex<BTreeMap<String, Engines>>);

#[derive(Clone, Default)]
struct Engines {
    accounts: Arc<SocketLoad>,
    public_only: Arc<SocketLoad>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct BySocket<T> {
    pub public: T,
    pub business: T,
    pub private: T,
    /// Private sockets that carry the public topics too.
    pub mixed: T,
}

impl<T> BySocket<T> {
    fn of(read: impl Fn(SocketUse) -> T) -> Self {
        Self {
            public: read(SocketUse::Public),
            business: read(SocketUse::Business),
            private: read(SocketUse::Private),
            mixed: read(SocketUse::Mixed),
        }
    }
}

impl BySocket<u64> {
    fn sum(&self) -> u64 {
        self.public + self.business + self.private + self.mixed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub engines: usize,
    pub sockets: BySocket<usize>,
    /// Since this process began, accounts that have ended included.
    pub received_bytes: BySocket<u64>,
}

impl Counts {
    fn of(load: &SocketLoad) -> Self {
        Self {
            engines: load.accounts(),
            sockets: BySocket::of(|socket| load.open(socket)),
            received_bytes: BySocket::of(|socket| load.received(socket)),
        }
    }

    fn line(&self, before: &Self, seconds: f64) -> String {
        let bytes = (self.received_bytes.sum()).saturating_sub(before.received_bytes.sum());
        let sockets = &self.sockets;
        format!(
            "{} public={} business={} private={} mixed={} kBps={:.0}",
            self.engines,
            sockets.public,
            sockets.business,
            sockets.private,
            sockets.mixed,
            bytes as f64 / 1000.0 / seconds,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VenueCounts {
    pub accounts: Counts,
    pub public_only: Counts,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub venues: BTreeMap<String, VenueCounts>,
    /// This process's memory; null where the system does not say.
    pub resident_bytes: Option<u64>,
    pub checked_at: u64,
}

impl ExchangeLoad {
    /// What the engines on `venue` count themselves in.
    pub fn of(&self, venue: &str, public_only: bool) -> Arc<SocketLoad> {
        let mut venues = self.0.lock().unwrap();
        let engines = venues.entry(venue.to_owned()).or_default();
        if public_only {
            engines.public_only.clone()
        } else {
            engines.accounts.clone()
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let venues = self.0.lock().unwrap();
        Snapshot {
            venues: venues
                .iter()
                .map(|(venue, engines)| {
                    let counts = VenueCounts {
                        accounts: Counts::of(&engines.accounts),
                        public_only: Counts::of(&engines.public_only),
                    };
                    (venue.clone(), counts)
                })
                .collect(),
            resident_bytes: resident_bytes(),
            checked_at: now_ms(),
        }
    }
}

impl Snapshot {
    /// One line for the `seconds` since `before`; exchanges with no engine are left out.
    fn log_line(&self, before: &Self, seconds: f64) -> String {
        let venues: Vec<String> = self
            .venues
            .iter()
            .filter(|(_, now)| now.accounts.engines + now.public_only.engines > 0)
            .map(|(venue, now)| {
                let then = before.venues.get(venue).copied().unwrap_or_default();
                let accounts = now.accounts.line(&then.accounts, seconds);
                let public_only = now.public_only.line(&then.public_only, seconds);
                format!("{venue} accounts={accounts}, publicOnly={public_only}")
            })
            .collect();
        let memory = self
            .resident_bytes
            .map_or("unknown".into(), |bytes| (bytes / 1_000_000).to_string());
        format!("exchange load: memoryMB={memory}; {}", venues.join("; "))
    }
}

fn resident_bytes() -> Option<u64> {
    resident_of(&std::fs::read_to_string("/proc/self/status").ok()?)
}

fn resident_of(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// One server-owned task; each delay starts after the preceding line.
pub async fn log_periodically(
    load: Arc<ExchangeLoad>,
    mut closing: tokio::sync::watch::Receiver<bool>,
) {
    let (mut before, mut at) = (load.snapshot(), Instant::now());
    while !*closing.borrow() {
        tokio::select! {
            biased;
            _ = closing.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                let (now, read_at) = (load.snapshot(), Instant::now());
                let seconds = read_at.duration_since(at).as_secs_f64();
                crate::state::Log::info(&now.log_line(&before, seconds));
                (before, at) = (now, read_at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(engines: usize, public: usize, private: usize, received: u64) -> Counts {
        Counts {
            engines,
            sockets: BySocket {
                public,
                private,
                ..Default::default()
            },
            received_bytes: BySocket {
                public: received,
                private: 1_000,
                ..Default::default()
            },
        }
    }

    fn snapshot(venues: &[(&str, Counts, Counts)]) -> Snapshot {
        Snapshot {
            venues: venues
                .iter()
                .map(|(venue, accounts, public_only)| {
                    let counts = VenueCounts {
                        accounts: *accounts,
                        public_only: *public_only,
                    };
                    ((*venue).to_owned(), counts)
                })
                .collect(),
            resident_bytes: Some(300_000_000),
            checked_at: 1,
        }
    }

    #[test]
    fn the_line_gives_the_rate_since_the_last_one_and_leaves_out_empty_exchanges() {
        let none = Counts::default();
        let before = snapshot(&[("bybit", counts(2, 2, 2, 50_000), none)]);
        let now = snapshot(&[
            ("bybit", counts(3, 3, 3, 650_000), counts(1, 1, 0, 59_000)),
            ("okx", counts(0, 0, 0, 9_000_000), none),
        ]);
        assert_eq!(
            now.log_line(&before, 60.0),
            "exchange load: memoryMB=300; bybit accounts=3 public=3 business=0 private=3 mixed=0 kBps=10, \
             publicOnly=1 public=1 business=0 private=0 mixed=0 kBps=1"
        );
    }

    #[test]
    fn accounts_and_public_only_engines_are_counted_apart() {
        let load = ExchangeLoad::default();
        let bybit = load.of("bybit", false);
        assert!(Arc::ptr_eq(&bybit, &load.of("bybit", false)));
        assert!(!Arc::ptr_eq(&bybit, &load.of("bybit", true)));
        assert!(!Arc::ptr_eq(&bybit, &load.of("okx", false)));
        assert_eq!(load.snapshot().venues["bybit"], VenueCounts::default());
    }

    #[test]
    fn resident_memory_is_read_in_bytes_or_not_at_all() {
        let status = "Name:\tx\nVmHWM:\t  900 kB\nVmRSS:\t  296548 kB\n";
        assert_eq!(resident_of(status), Some(296_548 * 1024));
        assert_eq!(resident_of("Name:\tx\n"), None);
        assert_eq!(resident_of("VmRSS:\tlots\n"), None);
    }
}
