//! Per-user venue request allowances, independent of account labels and keys.
use safe_cex_engine::request_budget::RequestClass;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const STARTUP_BURST: usize = 192;
pub(crate) const READ_BURST: usize = 240;
pub(crate) const WRITE_BURST: usize = 128;
const STARTUP_PER_SECOND: f64 = 2.;
const READ_PER_SECOND: f64 = 8.;
const WRITE_PER_SECOND: f64 = 16.;
const MAX_PAIRS: usize = 32768;
const IDLE_TTL: Duration = Duration::from_secs(96);

#[derive(Clone, Copy)]
enum Lane {
    Startup,
    Read,
    Write,
}
impl Lane {
    fn policy(self) -> (usize, f64, usize) {
        match self {
            Self::Startup => (STARTUP_BURST, STARTUP_PER_SECOND, 0),
            Self::Read => (READ_BURST, READ_PER_SECOND, 1),
            Self::Write => (WRITE_BURST, WRITE_PER_SECOND, 2),
        }
    }
}
struct Allowance {
    tokens: f64,
    at: Instant,
}
struct Entry {
    lanes: [Allowance; 3],
    used: Instant,
}
impl Entry {
    fn new(now: Instant) -> Self {
        Self {
            lanes: [STARTUP_BURST, READ_BURST, WRITE_BURST].map(|tokens| Allowance {
                tokens: tokens as f64,
                at: now,
            }),
            used: now,
        }
    }
}
#[derive(Default)]
pub(crate) struct Budget {
    entries: Mutex<HashMap<(String, String), Entry>>,
}
impl Budget {
    fn charge(&self, user: &str, venue: &str, lane: Lane, now: Instant) -> Result<(), ()> {
        let key = (user.to_owned(), family(venue).to_owned());
        let mut entries = self.entries.lock().map_err(|_| ())?;
        if !entries.contains_key(&key) && entries.len() >= MAX_PAIRS {
            entries.retain(|_, entry| now.saturating_duration_since(entry.used) < IDLE_TTL);
            if entries.len() >= MAX_PAIRS {
                return Err(());
            }
        }
        let entry = entries.entry(key).or_insert_with(|| Entry::new(now));
        let (burst, rate, index) = lane.policy();
        let allowance = &mut entry.lanes[index];
        allowance.tokens = (allowance.tokens
            + now.saturating_duration_since(allowance.at).as_secs_f64() * rate)
            .min(burst as f64);
        allowance.at = allowance.at.max(now);
        if allowance.tokens < 1. {
            return Err(());
        }
        allowance.tokens -= 1.;
        entry.used = entry.used.max(now);
        Ok(())
    }

    pub(crate) fn admission(
        self: &Arc<Self>,
        user: &str,
        venue: &str,
        probe: bool,
    ) -> safe_cex_native::RequestBudget {
        let budget = self.clone();
        let user = user.to_owned();
        let venue = venue.to_owned();
        Arc::new(move |class, startup| {
            let lane = if probe {
                Lane::Startup
            } else if class == RequestClass::OrderWrite {
                Lane::Write
            } else if startup {
                Lane::Startup
            } else {
                Lane::Read
            };
            budget.charge(&user, &venue, lane, Instant::now()).is_ok()
        })
    }
}

fn family(venue: &str) -> &str {
    match venue {
        "bybitinverse" | "bybitspot" | "bybitdemo" | "hyrotrader" => "bybit",
        "binancepm" | "binanceinverse" | "binancespot" | "binanceoptions" => "binance",
        "okxeu" | "okxdemo" | "okxeudemo" | "okxspot" | "okxdemospot" => "okx",
        "bitgetinverse" | "bitgetusdc" => "bitget",
        "kucoinspot" => "kucoin",
        "krakenspot" => "kraken",
        "hyperliquidspot" => "hyperliquid",
        "bingxspot" => "bingx",
        "coinbasespot" => "coinbase",
        "lighter-robinhood" => "lighter",
        _ => venue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn reads_cannot_spend_writes_or_another_users_allowance() {
        let budget = Budget::default();
        let now = Instant::now();
        for _ in 0..READ_BURST {
            assert!(budget.charge("heavy", "bybit", Lane::Read, now).is_ok());
        }
        assert!(budget.charge("heavy", "bybit", Lane::Read, now).is_err());
        for _ in 0..WRITE_BURST {
            assert!(budget.charge("heavy", "bybit", Lane::Write, now).is_ok());
        }
        assert!(budget.charge("heavy", "bybit", Lane::Write, now).is_err());
        assert!(budget.charge("normal", "bybit", Lane::Read, now).is_ok());
        assert!(budget.charge("heavy", "okx", Lane::Read, now).is_ok());
        assert!(
            budget
                .charge("heavy", "bybitspot", Lane::Read, now)
                .is_err()
        );
    }

    #[test]
    fn probes_and_startup_have_an_independent_bounded_allowance() {
        let budget = Budget::default();
        let now = Instant::now();
        for _ in 0..STARTUP_BURST {
            assert!(budget.charge("u", "binance", Lane::Startup, now).is_ok());
        }
        for _ in 0..100 {
            assert!(
                budget
                    .charge("u", "binancespot", Lane::Startup, now)
                    .is_err()
            );
        }
        assert!(budget.charge("u", "binance", Lane::Read, now).is_ok());
        assert!(budget.charge("u", "binance", Lane::Write, now).is_ok());
        assert!(
            budget
                .charge("other", "binance", Lane::Startup, now)
                .is_ok()
        );
        assert!(
            budget
                .charge("u", "binance", Lane::Startup, now + Duration::from_secs(1))
                .is_ok()
        );
    }

    #[test]
    fn normal_heavy_user_can_boot_eight_accounts_and_trade_while_reading() {
        let budget = Budget::default();
        let start = Instant::now();
        // Census: eight accounts; allow an eight-read proof and resident startup each.
        for _ in 0..8 * (2 * 8 + 4) {
            budget.charge("u", "bybit", Lane::Startup, start).unwrap();
        }
        // Eight accounts polling once/second, with two order actions each/second.
        for second in 0..600 {
            let now = start + Duration::from_secs(second);
            for _ in 0..8 {
                budget.charge("u", "bybit", Lane::Read, now).unwrap();
            }
            for _ in 0..16 {
                budget.charge("u", "bybit", Lane::Write, now).unwrap();
            }
        }
    }

    #[test]
    fn reconnects_do_not_reset_debt_and_idle_entries_can_be_reclaimed() {
        let budget = Budget::default();
        let now = Instant::now();
        for user in 0..MAX_PAIRS {
            budget
                .charge(&user.to_string(), "bybit", Lane::Read, now)
                .unwrap();
        }
        for _ in 1..READ_BURST {
            budget.charge("0", "bybit", Lane::Read, now).unwrap();
        }
        assert!(budget.charge("extra", "bybit", Lane::Read, now).is_err());
        assert!(budget.charge("0", "bybit", Lane::Read, now).is_err());
        assert!(budget.charge("0", "bybit", Lane::Write, now).is_ok());
        assert!(
            budget
                .charge("extra", "bybit", Lane::Read, now + IDLE_TTL)
                .is_ok()
        );
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use safe_cex_engine::request_context::RoutingIntent;
    use safe_cex_engine::{HttpRequest, Method, RequestId};
    use safe_cex_native::{HttpPrepareError, NetworkTransport, Transport};

    fn packet() -> HttpRequest {
        HttpRequest {
            id: RequestId(1),
            method: Method::Post,
            route: None,
            timeout_ms: Some(5000),
            url: "https://venue.invalid/info".into(),
            headers: vec![],
            signer_headers: vec![],
            body: Some("{}".into()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn posted_reads_pages_and_write_prerequisites_use_separate_shared_allowances() {
        let budget = Arc::new(Budget::default());
        let account =
            || NetworkTransport::new().with_request_budget(budget.admission("u", "bybit", false));
        let transport = account();
        for _ in 0..READ_BURST {
            transport
                .prepare_http_account(
                    packet(),
                    RoutingIntent::Public,
                    RequestClass::History,
                    false,
                    false,
                )
                .await
                .unwrap();
        }
        // A different account/connection and sibling product cannot reset the owner allowance.
        let sibling =
            NetworkTransport::new().with_request_budget(budget.admission("u", "bybitspot", false));
        assert!(matches!(
            sibling
                .prepare_http_account(
                    packet(),
                    RoutingIntent::Public,
                    RequestClass::OrderRead,
                    false,
                    false
                )
                .await,
            Err(HttpPrepareError::BudgetRefused)
        ));
        // A read prerequisite of a write keeps its semantic class but uses the write reserve.
        account()
            .prepare_http_account(
                packet(),
                RoutingIntent::Public,
                RequestClass::OrderRead,
                false,
                true,
            )
            .await
            .unwrap();
        let other =
            NetworkTransport::new().with_request_budget(budget.admission("normal", "bybit", false));
        other
            .prepare_http_account(
                packet(),
                RoutingIntent::Public,
                RequestClass::History,
                false,
                false,
            )
            .await
            .unwrap();
        let probe =
            NetworkTransport::new().with_request_budget(budget.admission("u", "bybit", true));
        for _ in 0..STARTUP_BURST {
            probe
                .prepare_http_classified(packet(), RoutingIntent::Public, RequestClass::OrderWrite)
                .await
                .unwrap();
        }
        assert!(matches!(
            probe
                .prepare_http_classified(packet(), RoutingIntent::Public, RequestClass::Read)
                .await,
            Err(HttpPrepareError::BudgetRefused)
        ));
        transport
            .prepare_http_account(
                packet(),
                RoutingIntent::Public,
                RequestClass::OrderWrite,
                false,
                true,
            )
            .await
            .unwrap();
    }
}
