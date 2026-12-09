//! Account starts are paced per process (one egress IP), so a mass reconnect
//! queues inits instead of stampeding venue logins.
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

pub struct Pacer {
    spacing: Duration,
    jitter: Duration,
    next: Mutex<Option<Instant>>,
}

impl Pacer {
    pub fn new(per_second: u32, jitter: Duration) -> Self {
        Self {
            spacing: Duration::from_secs(1) / per_second.max(1),
            jitter,
            next: Mutex::new(None),
        }
    }

    pub(crate) fn idle(&self) -> bool {
        self.next
            .try_lock()
            .is_ok_and(|next| next.is_none_or(|at| at <= Instant::now()))
    }

    /// Only an actual start advances the clock; dropping a waiter returns its place.
    pub async fn admit(&self) {
        let mut next = self.next.lock().await;
        if let Some(slot) = *next {
            tokio::time::sleep_until(slot).await;
        }
        *next = Some(Instant::now() + self.spacing + self.random_jitter());
    }

    #[cfg(test)]
    pub(crate) fn defer_for_test(&self, delay: Duration) {
        *self.next.try_lock().unwrap() = Some(Instant::now() + delay);
    }

    fn random_jitter(&self) -> Duration {
        let mut bytes = [0u8; 2];
        let _ = getrandom::getrandom(&mut bytes);
        let fraction = f64::from(u16::from_le_bytes(bytes)) / f64::from(u16::MAX);
        self.jitter.mul_f64(fraction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn canceled_waits_return_their_future_slots() {
        use std::future::Future;
        use std::task::Poll;
        let pacer = Pacer::new(10, Duration::ZERO);
        pacer.admit().await;
        for _ in 0..40 {
            let wait = pacer.admit();
            tokio::pin!(wait);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        let start = Instant::now();
        pacer.admit().await;
        assert!(start.elapsed() <= Duration::from_millis(101));
    }

    #[tokio::test(start_paused = true)]
    async fn starts_are_spaced_and_the_first_is_immediate() {
        let pacer = Pacer::new(10, Duration::ZERO);
        let start = Instant::now();
        pacer.admit().await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        for _ in 0..4 {
            pacer.admit().await;
        }
        assert_eq!(start.elapsed(), Duration::from_millis(400));
    }
}
