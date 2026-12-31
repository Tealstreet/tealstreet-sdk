//! A hosted nuke's cancels of the orders its stopped chases and TWAPs still rest (TEAL-1034):
//! bounded tries, never a resend of an unknown outcome, and a list of what may still be open.
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;

use safe_cex_engine::engine::{Command, CommandId};
use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, VenueError};
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::write_plan::ElementResult;

use crate::{AccountPort, executor};

/// How many times one cancel is sent, the first included.
pub const CLEANUP_TRIES: u32 = 3;
/// The wait before the second try; the third waits twice this.
const CLEANUP_RETRY_MS: u64 = 500;

/// An algo order a nuke could not prove ended; `id` is `None` when the exchange never named it.
#[derive(Clone, Debug, PartialEq)]
pub struct LeftOpen {
    pub symbol: String,
    pub id: Option<String>,
}

pub struct NukeCleanup {
    port: Rc<dyn AccountPort>,
    left: RefCell<Vec<LeftOpen>>,
    cancelled: RefCell<Vec<String>>,
}

impl NukeCleanup {
    pub fn new(port: Rc<dyn AccountPort>) -> Self {
        Self {
            port,
            left: RefCell::default(),
            cancelled: RefCell::default(),
        }
    }

    pub fn note_left_open(&self, symbol: &str, id: Option<&str>) {
        self.left.borrow_mut().push(LeftOpen {
            symbol: symbol.to_owned(),
            id: id.map(str::to_owned),
        });
    }

    pub fn left_open(&self) -> Vec<LeftOpen> {
        self.left.borrow().clone()
    }

    /// Whether the store still shows an order open whose cancel the exchange accepted.
    pub fn awaits_rows(&self) -> bool {
        let store = self.port.store();
        self.cancelled.borrow().iter().any(|id| {
            store.order(id).is_some_and(|row| {
                !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled)
            })
        })
    }

    /// Sends the cancel `build` makes, again only while the last one provably did nothing and
    /// `resting` still holds. Each try waits `answer_ms`; silence is an unknown outcome.
    /// `reduces` is as for [`AccountPort::cancel_own_orders`].
    pub async fn cancel(
        &self,
        answer_ms: u64,
        reduces: Option<&str>,
        resting: impl Fn() -> bool,
        build: impl Fn(CommandId) -> Command,
    ) -> Result<String, VenueError> {
        let mut tries = 0;
        loop {
            tries += 1;
            let command = build(self.port.next_command_id());
            let ids: Vec<String> = match &command {
                Command::CancelOrders { ids, .. } => ids.clone(),
                Command::CancelOrdersWithSymbols { orders, .. } => {
                    orders.iter().map(|order| order.id.clone()).collect()
                }
                _ => Vec::new(),
            };
            let sent = self.port.cancel_own_orders(command, reduces, None);
            let error = match executor::timeout(answer_ms, sent).await {
                Ok(Ok(done)) => {
                    self.cancelled.borrow_mut().extend(ids);
                    return Ok(done);
                }
                Ok(Err(error)) => error,
                Err(_) => VenueError::new(format!(
                    "The cancel got no answer in {} s",
                    answer_ms / 1000
                ))
                .kind(ErrorKind::Timeout)
                .outcome(Outcome::Unknown),
            };
            if tries == CLEANUP_TRIES || !did_nothing(&error) {
                return Err(error);
            }
            executor::sleep_ms(CLEANUP_RETRY_MS * u64::from(tries)).await;
            if !resting() {
                return Ok("null".into());
            }
        }
    }
}

/// The cancel provably had no effect: never sent, or turned away by a rate limit. Phemex's
/// capacity refusal is left out, as its cancels are never resent (`phemex_capacity_refusal`).
fn did_nothing(error: &VenueError) -> bool {
    let refused = match error.outcome {
        Some(Outcome::NotSent) => true,
        Some(Outcome::Rejected) => error.kind == Some(ErrorKind::RateLimited),
        _ => false,
    };
    refused
        && error.partial.is_none()
        && error.cause_code != Some(ErrorCause::PhemexTradingCapacity)
        && error.elements.as_ref().is_none_or(|rows| {
            rows.iter().all(|row| match &row.result {
                ElementResult::NotSent { error: Some(error) } => {
                    error.outcome != Some(Outcome::Unknown)
                }
                ElementResult::NotSent { error: None } => true,
                _ => false,
            })
        })
}

/// Runs every task to its end at once, so one slow cancel never holds back another.
pub async fn run_together<'a>(tasks: impl Iterator<Item = Pin<Box<dyn Future<Output = ()> + 'a>>>) {
    let mut tasks: Vec<_> = tasks.collect();
    std::future::poll_fn(|cx| {
        tasks.retain_mut(|task| task.as_mut().poll(cx).is_pending());
        if tasks.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_cancel_that_provably_did_nothing_is_sent_again() {
        let error = |outcome| VenueError::new("synthetic").outcome(outcome);
        assert!(did_nothing(&error(Outcome::NotSent)));
        assert!(did_nothing(
            &error(Outcome::Rejected).kind(ErrorKind::RateLimited)
        ));
        assert!(!did_nothing(&error(Outcome::Rejected)));
        assert!(!did_nothing(&error(Outcome::Unknown)));
        assert!(!did_nothing(&VenueError::new("no outcome")));
        let mut capacity = error(Outcome::NotSent);
        capacity.cause_code = Some(ErrorCause::PhemexTradingCapacity);
        assert!(!did_nothing(&capacity));
    }
}
