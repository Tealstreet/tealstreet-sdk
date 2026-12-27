//! Placements a venue answers before it takes or refuses the order (TEAL-1172, TEAL-1287).
//!
//! The engine reports each decision as `order.accepted` or `order.rejected`. safe-cex's
//! `placementConfirmation.ts` waits for them for a page's own placements; this is the same wait
//! for the senders that run in Rust: TWAP, chase and DELEGATED.
use std::cell::RefCell;
use std::collections::VecDeque;

use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, Partial, VenueError};
use safe_cex_engine::log::code;
use tokio::sync::Notify;

use crate::{CommandFuture, executor};

/// `PLACEMENT_DECISION_WAIT_MS` in `placementConfirmation.ts`; past it the outcome is unknown.
pub const DECISION_WAIT_MS: u64 = 5_000;

/// A decision can beat the placement's own answer, so recent ones are kept.
const KEPT: usize = 256;

const UNCONFIRMED: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

/// The venues of `placementConfirmation.ts` whose algo and DELEGATED placements wait too.
pub fn decides_after_answer(venue: &str) -> bool {
    venue == "paradex"
}

#[derive(Default)]
struct Decision {
    id: String,
    accepted: bool,
    refusal: Option<VenueError>,
}

/// The decisions heard on one account feed, and what they make of a placement.
#[derive(Default)]
pub struct DecisionLog {
    seen: VecDeque<Decision>,
}

impl DecisionLog {
    /// Keeps one engine event; false when it decides no order. `field` reads an event field as text.
    pub fn note(
        &mut self,
        event: &str,
        message: &str,
        field: impl Fn(&str) -> Option<String>,
    ) -> bool {
        let refused = event == code::ORDER_REJECTED;
        if !refused && event != code::ORDER_ACCEPTED {
            return false;
        }
        let Some(id) = field("orderId") else {
            return false;
        };
        // An order that filled in part took effect; a stop or target that did still protects nothing.
        let leg = field("orderType")
            .is_some_and(|kind| kind == "stop_market" || kind == "take_profit_market");
        let took_effect = !refused || (field("filled").is_some() && !leg);
        let index = match self.seen.iter().position(|decision| decision.id == id) {
            Some(index) => index,
            None => {
                if self.seen.len() == KEPT {
                    self.seen.pop_front();
                }
                self.seen.push_back(Decision {
                    id,
                    ..Decision::default()
                });
                self.seen.len() - 1
            }
        };
        let decision = &mut self.seen[index];
        if took_effect {
            decision.accepted = true;
        } else {
            let mut error = VenueError::new(message).outcome(Outcome::Rejected);
            if field("causeCode").as_deref() == ErrorCause::PostOnlyWouldTake.order_refusal_str() {
                error = error
                    .kind(ErrorKind::Rejected)
                    .cause_code(ErrorCause::PostOnlyWouldTake);
            }
            decision.refusal = Some(error);
        }
        true
    }

    /// Whether [`result`](Self::result) tells this order as refused; one that filled in part is not.
    pub fn refused(&self, id: &str) -> bool {
        self.seen
            .iter()
            .any(|decision| decision.id == id && decision.refusal.is_some())
    }

    /// What `ids`, from a placement's answer, came to: `None` while one has no decision and the wait
    /// is not `over`, `Ok` when the answer stands. `failure` is the answer's own error, if any.
    pub fn result(
        &self,
        ids: &[String],
        failure: Option<&VenueError>,
        over: bool,
    ) -> Option<Result<(), VenueError>> {
        let (mut live, mut undecided, mut refusals) = (Vec::new(), Vec::new(), Vec::new());
        for id in ids {
            match self.seen.iter().find(|decision| decision.id == *id) {
                Some(Decision {
                    refusal: Some(error),
                    ..
                }) => refusals.push(error),
                Some(_) => live.push(id.clone()),
                None => undecided.push(id.clone()),
            }
        }
        if !undecided.is_empty() && !over {
            return None;
        }
        if undecided.is_empty() && refusals.is_empty() {
            return Some(Ok(()));
        }
        let mut told: Vec<&str> = Vec::new();
        for error in failure.into_iter().chain(refusals.iter().copied()) {
            if !told.contains(&error.message.as_str()) {
                told.push(&error.message);
            }
        }
        let mut message = told.join(". ");
        let mut add = |note: String| {
            if !message.is_empty() {
                message.push_str(if message.ends_with('.') { " " } else { ". " });
            }
            message.push_str(&note);
        };
        if !live.is_empty() {
            add(format!("Placed: {}.", named(&live)));
        }
        if !undecided.is_empty() {
            add(format!(
                "The exchange hasn’t confirmed {}. {UNCONFIRMED}",
                named(&undecided)
            ));
        }
        let unknown = !undecided.is_empty()
            || failure.is_some_and(|error| error.outcome == Some(Outcome::Unknown));
        let mut error = failure
            .or(refusals.first().copied())
            .cloned()
            .unwrap_or_default();
        error.message = message;
        error.outcome = Some(if unknown {
            Outcome::Unknown
        } else {
            Outcome::Rejected
        });
        // The rows of a partly refused answer called these orders placed.
        if !refusals.is_empty() {
            error.elements = None;
        }
        live.extend(undecided);
        error.partial = (!live.is_empty()).then(|| {
            Box::new(Partial {
                order_ids: live,
                total: None,
                failed_index: None,
            })
        });
        Some(Err(error))
    }
}

fn named(ids: &[String]) -> String {
    let noun = if ids.len() > 1 { "IDs" } else { "ID" };
    format!("{noun} {}", ids.join(", "))
}

/// A port's decisions, and the placements waiting on them.
#[derive(Default)]
pub struct Decisions {
    log: RefCell<DecisionLog>,
    heard: Notify,
}

impl Decisions {
    /// See [`DecisionLog::note`].
    pub fn note(&self, event: &str, message: &str, field: impl Fn(&str) -> Option<String>) {
        if self.log.borrow_mut().note(event, message, field) {
            self.heard.notify_waiters();
        }
    }

    /// The placement `sent` once the venue has taken or refused each order it answered with, or
    /// [`DECISION_WAIT_MS`] after that answer.
    pub async fn decided(&self, sent: CommandFuture) -> Result<String, VenueError> {
        self.confirm(sent.await).await
    }

    /// `answer`, already here, once each of its orders is decided or [`DECISION_WAIT_MS`] from now.
    /// Several polled together share one wait.
    pub async fn confirm(&self, answer: Result<String, VenueError>) -> Result<String, VenueError> {
        let (ids, failure) = match &answer {
            Ok(ids) => (serde_json::from_str(ids).unwrap_or_default(), None),
            Err(error) => (
                error
                    .partial
                    .as_ref()
                    .map_or_else(Vec::new, |partial| partial.order_ids.clone()),
                Some(error),
            ),
        };
        let every = async {
            loop {
                let mut heard = std::pin::pin!(self.heard.notified());
                heard.as_mut().enable();
                let result = self.log.borrow().result(&ids, failure, false);
                if let Some(result) = result {
                    return result;
                }
                heard.await;
            }
        };
        let result = match executor::timeout(DECISION_WAIT_MS, every).await {
            Ok(result) => Some(result),
            Err(_) => self.log.borrow().result(&ids, failure, true),
        };
        match result {
            Some(Err(error)) => Err(error),
            _ => answer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Event<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    fn heard(events: &[Event<'_>]) -> DecisionLog {
        let mut log = DecisionLog::default();
        for (event, message, fields) in events {
            log.note(event, message, |name| {
                fields
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            });
        }
        log
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn one_undecided_order_keeps_a_batch_waiting_then_makes_it_unknown() {
        let log = heard(&[
            (code::ORDER_ACCEPTED, "", &[("orderId", "a")]),
            (code::ORDER_REJECTED, "no margin", &[("orderId", "b")]),
            ("ws.closed", "", &[("orderId", "c")]),
        ]);
        let batch = ids(&["a", "b", "c"]);
        assert!(log.result(&batch, None, false).is_none());
        let error = log.result(&batch, None, true).unwrap().unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.partial.unwrap().order_ids, ids(&["a", "c"]));
        assert_eq!(
            error.message,
            format!("no margin. Placed: ID a. The exchange hasn’t confirmed ID c. {UNCONFIRMED}")
        );
    }

    #[test]
    fn a_lone_refusal_keeps_its_exact_words_and_leaves_nothing_open() {
        let log = heard(&[(
            code::ORDER_REJECTED,
            "refused by the exchange",
            &[("orderId", "a"), ("causeCode", "POST_ONLY_WOULD_TAKE")],
        )]);
        let error = log.result(&ids(&["a"]), None, false).unwrap().unwrap_err();
        assert_eq!(error.message, "refused by the exchange");
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(error.cause_code, Some(ErrorCause::PostOnlyWouldTake));
        assert!(error.partial.is_none());
    }

    #[test]
    fn a_refusal_after_a_partial_fill_took_effect_except_on_a_stop() {
        let log = heard(&[
            (
                code::ORDER_REJECTED,
                "m",
                &[("orderId", "a"), ("orderType", "limit"), ("filled", "0.5")],
            ),
            (
                code::ORDER_REJECTED,
                "stop refused",
                &[
                    ("orderId", "s"),
                    ("orderType", "stop_market"),
                    ("filled", "0.5"),
                ],
            ),
        ]);
        assert_eq!(log.result(&ids(&["a"]), None, false), Some(Ok(())));
        let error = log
            .result(&ids(&["a", "s"]), None, false)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.message, "stop refused. Placed: ID a.");
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(error.partial.unwrap().order_ids, ids(&["a"]));
    }

    #[test]
    fn a_batch_that_failed_part_way_loses_the_orders_refused_later() {
        let log = heard(&[(code::ORDER_REJECTED, "no margin", &[("orderId", "a")])]);
        let failure = VenueError::new("second part refused")
            .outcome(Outcome::Rejected)
            .partial_ids(&ids(&["a"]));
        let error = log
            .result(&ids(&["a"]), Some(&failure), false)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.message, "second part refused. no margin");
        assert!(error.partial.is_none());
        assert_eq!(error.outcome, Some(Outcome::Rejected));
    }
}
