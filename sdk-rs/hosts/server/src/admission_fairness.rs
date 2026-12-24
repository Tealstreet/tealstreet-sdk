//! Per-user work bounds shared by possession proofs and account construction.
use crate::pacing::Pacer;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const USER_CONCURRENCY: usize = 8;
const USER_RATE: u32 = 2;
const TRACKED_USERS: usize = 4096;
pub(crate) const BUSY: &str = "Account connections are busy; please try again shortly";

#[derive(Default)]
pub(crate) struct Fairness(Mutex<HashMap<String, Arc<User>>>);

struct User {
    pacer: Pacer,
    active: std::sync::atomic::AtomicUsize,
}

pub(crate) struct Permit(Arc<User>);

impl Fairness {
    pub(crate) fn reserve(&self, user: &str) -> Result<Permit, &'static str> {
        let mut users = self.0.lock().unwrap();
        users.retain(|_, state| {
            state.active.load(std::sync::atomic::Ordering::Relaxed) != 0 || !state.pacer.idle()
        });
        if !users.contains_key(user) && users.len() >= TRACKED_USERS {
            return Err(BUSY);
        }
        let state = users.entry(user.to_owned()).or_insert_with(|| {
            Arc::new(User {
                pacer: Pacer::new(USER_RATE, Duration::ZERO),
                active: std::sync::atomic::AtomicUsize::new(0),
            })
        });
        if state.active.load(std::sync::atomic::Ordering::Relaxed) >= USER_CONCURRENCY {
            return Err(BUSY);
        }
        state
            .active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Permit(state.clone()))
    }
}

impl Permit {
    pub(crate) async fn admit(&self, global: &Pacer) {
        self.0.pacer.admit().await;
        global.admit().await;
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::Poll;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn users_have_separate_concurrency_and_rates_with_a_shared_ceiling() {
        let fairness = Fairness::default();
        let global = Pacer::new(7, Duration::ZERO);
        let alice: Vec<_> = (0..USER_CONCURRENCY)
            .map(|_| fairness.reserve("alice").unwrap())
            .collect();
        assert!(fairness.reserve("alice").is_err());
        let bob = fairness.reserve("bob").unwrap();
        let start = Instant::now();
        alice[0].admit(&global).await;
        bob.admit(&global).await;
        assert!(start.elapsed() >= Duration::from_secs(1) / 7);
        assert!(start.elapsed() < Duration::from_millis(500));
        alice[1].admit(&global).await;
        assert!(start.elapsed() >= Duration::from_millis(500));
        drop(alice);
        assert!(fairness.reserve("alice").is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn canceled_and_timed_out_work_returns_concurrency_without_rate_reset() {
        let fairness = Fairness::default();
        let global = Pacer::new(7, Duration::ZERO);
        let first = fairness.reserve("alice").unwrap();
        first.admit(&global).await;
        drop(first);
        let permit = fairness.reserve("alice").unwrap();
        let start = Instant::now();
        {
            let wait = permit.admit(&global);
            tokio::pin!(wait);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), wait)
                    .await
                    .is_err()
            );
        }
        drop(permit);
        let permit = fairness.reserve("alice").unwrap();
        permit.admit(&global).await;
        assert!(start.elapsed() >= Duration::from_millis(500));
        assert!(start.elapsed() < Duration::from_millis(502));
        drop(permit);
        tokio::time::advance(Duration::from_secs(1)).await;
        drop(fairness.reserve("bob").unwrap());
        assert!(!fairness.0.lock().unwrap().contains_key("alice"));
    }
}
