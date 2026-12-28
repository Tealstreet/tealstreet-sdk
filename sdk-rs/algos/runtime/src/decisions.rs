//! Placements a venue answers before it takes or refuses the order (TEAL-1172, TEAL-1287).
//!
//! The engine reports each decision as `order.accepted` or `order.rejected`, and a fill shows that
//! an order took effect: Paradex reports no acceptance for one first seen partly filled. safe-cex's
//! `placementConfirmation.ts` waits for them for a page's own placements; this is the same wait
//! for the senders that run in Rust: TWAP, chase and DELEGATED.
use std::cell::RefCell;
use std::collections::VecDeque;

use safe_cex_engine::engine::Command;
use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, Partial, VenueError};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{OrderType, PlaceOrderOpts};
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

/// Which of a placement's orders are stops or targets, as its caller sent them: part of one filling
/// doesn't show that the rest still protects the position.
#[derive(Clone, Default)]
pub struct Legs {
    /// Whether each order sent is one itself.
    own: Vec<bool>,
    /// Whether the first order carries one, whose ID follows its own in the answer.
    attached: bool,
}

impl Legs {
    pub fn of(command: &Command) -> Self {
        match command {
            Command::PlaceOrders { orders, .. } => Self::new(orders),
            _ => Self::default(),
        }
    }

    pub fn new(orders: &[PlaceOrderOpts]) -> Self {
        let set = |price: Option<f64>| price.is_some_and(|price| price != 0.);
        Self {
            own: orders
                .iter()
                .map(|order| matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit))
                .collect(),
            attached: orders
                .first()
                .is_some_and(|order| set(order.stop_loss) || set(order.take_profit)),
        }
    }

    /// `isProtective` in `placementConfirmation.ts`: the order at `index` of the `count` answered.
    fn protective(&self, count: usize, index: usize) -> bool {
        if self.own.len() == 1 && index > 0 {
            return self.attached;
        }
        self.own.len() == count && self.own[index]
    }
}

#[derive(Default)]
struct Decision {
    id: String,
    accepted: bool,
    filled: bool,
    refusal: Option<Refusal>,
}

struct Refusal {
    error: VenueError,
    /// Of a stop or target.
    leg: bool,
}

impl Decision {
    /// An order that filled in part took effect; a stop or target that did still protects nothing.
    fn refused(&self) -> Option<&VenueError> {
        self.refusal
            .as_ref()
            .filter(|refusal| refusal.leg || !self.filled)
            .map(|refusal| &refusal.error)
    }
}

/// What a placement's orders came to.
struct Sorted<'a> {
    live: Vec<String>,
    refused: Vec<&'a VenueError>,
    undecided: Vec<String>,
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
        let leg = field("orderType")
            .is_some_and(|kind| kind == "stop_market" || kind == "take_profit_market");
        let filled = field("filled").is_some();
        let decision = self.entry(id);
        if !refused {
            decision.accepted = true;
            return true;
        }
        decision.filled |= filled;
        let mut error = VenueError::new(message).outcome(Outcome::Rejected);
        if field("causeCode").as_deref() == ErrorCause::PostOnlyWouldTake.order_refusal_str() {
            error = error
                .kind(ErrorKind::Rejected)
                .cause_code(ErrorCause::PostOnlyWouldTake);
        }
        decision.refusal = Some(Refusal { error, leg });
        true
    }

    /// Keeps a fill of the order `id`.
    pub fn note_fill(&mut self, id: &str) {
        if !id.is_empty() {
            self.entry(id.to_owned()).filled = true;
        }
    }

    fn entry(&mut self, id: String) -> &mut Decision {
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
        &mut self.seen[index]
    }

    /// Whether [`result`](Self::result) tells this order as refused; one that filled in part is not.
    pub fn refused(&self, id: &str) -> bool {
        self.seen
            .iter()
            .any(|decision| decision.id == id && decision.refused().is_some())
    }

    /// What is known of `ids`. A stop's or target's fill counts only once the wait is `over`.
    fn sorted(&self, ids: &[String], legs: &Legs, over: bool) -> Sorted<'_> {
        let mut sorted = Sorted {
            live: Vec::new(),
            refused: Vec::new(),
            undecided: Vec::new(),
        };
        for (index, id) in ids.iter().enumerate() {
            let seen = self.seen.iter().find(|decision| decision.id == *id);
            if let Some(error) = seen.and_then(Decision::refused) {
                sorted.refused.push(error);
            } else if seen.is_some_and(|decision| {
                decision.accepted
                    || decision.refusal.is_some()
                    || (decision.filled && (over || !legs.protective(ids.len(), index)))
            }) {
                sorted.live.push(id.clone());
            } else {
                sorted.undecided.push(id.clone());
            }
        }
        sorted
    }

    /// What `ids`, from a placement's answer, came to: `None` while one has no decision and the wait
    /// is not `over`, `Ok` when the answer stands. `failure` is the answer's own error, if any.
    pub fn result(
        &self,
        ids: &[String],
        legs: &Legs,
        failure: Option<&VenueError>,
        over: bool,
    ) -> Option<Result<(), VenueError>> {
        let Sorted {
            mut live,
            refused: refusals,
            undecided,
        } = self.sorted(ids, legs, over);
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

    /// Fills of the orders `ids`.
    pub fn note_fills<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        let mut heard = false;
        for id in ids {
            self.log.borrow_mut().note_fill(id);
            heard = true;
        }
        if heard {
            self.heard.notify_waiters();
        }
    }

    /// The placement `sent` once the venue has taken or refused each order it answered with, or
    /// [`DECISION_WAIT_MS`] after that answer.
    pub async fn decided(&self, sent: CommandFuture, legs: Legs) -> Result<String, VenueError> {
        self.confirm(sent.await, legs).await
    }

    /// `answer`, already here, once each of its orders is decided or [`DECISION_WAIT_MS`] from now.
    /// Several polled together share one wait.
    pub async fn confirm(
        &self,
        answer: Result<String, VenueError>,
        legs: Legs,
    ) -> Result<String, VenueError> {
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
                let result = self.log.borrow().result(&ids, &legs, failure, false);
                if let Some(result) = result {
                    return result;
                }
                heard.await;
            }
        };
        let result = match executor::timeout(DECISION_WAIT_MS, every).await {
            Ok(result) => Some(result),
            Err(_) => self.log.borrow().result(&ids, &legs, failure, true),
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
        assert!(log.result(&batch, &Legs::default(), None, false).is_none());
        let error = log
            .result(&batch, &Legs::default(), None, true)
            .unwrap()
            .unwrap_err();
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
        let error = log
            .result(&ids(&["a"]), &Legs::default(), None, false)
            .unwrap()
            .unwrap_err();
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
        assert_eq!(
            log.result(&ids(&["a"]), &Legs::default(), None, false),
            Some(Ok(()))
        );
        let error = log
            .result(&ids(&["a", "s"]), &Legs::default(), None, false)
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
            .result(&ids(&["a"]), &Legs::default(), Some(&failure), false)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.message, "second part refused. no margin");
        assert!(error.partial.is_none());
        assert_eq!(error.outcome, Some(Outcome::Rejected));
    }

    /// The same cases run against `placementConfirmation.ts` in `placementConfirmation.test.ts`.
    #[test]
    fn the_shared_cases_come_to_the_same_as_in_typescript() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/placement-decisions.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let name = &case["name"];
            let orders: Vec<PlaceOrderOpts> = case["orders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|order| {
                    let mut order = order.clone();
                    order["symbol"] = "BTCUSD".into();
                    order["side"] = "buy".into();
                    order["amount"] = 1.into();
                    serde_json::from_value(order).unwrap()
                })
                .collect();
            let mut log = DecisionLog::default();
            for heard in case["heard"].as_array().unwrap() {
                if let Some(id) = heard["fill"].as_str() {
                    log.note_fill(id);
                    continue;
                }
                let (event, id) = match heard["accepted"].as_str() {
                    Some(id) => (code::ORDER_ACCEPTED, id),
                    None => (code::ORDER_REJECTED, heard["refused"].as_str().unwrap()),
                };
                assert!(log.note(event, id, |field| match field {
                    "orderId" => Some(id.to_owned()),
                    "orderType" => heard[field].as_str().map(str::to_owned),
                    _ => heard.get(field).map(ToString::to_string),
                }));
            }
            let ids: Vec<String> = serde_json::from_value(case["ids"].clone()).unwrap();
            let legs = Legs::new(&orders);
            assert_eq!(
                log.result(&ids, &legs, None, false).is_some(),
                case["endsWait"],
                "{name}"
            );
            let sorted = log.sorted(&ids, &legs, true);
            let refused: Vec<_> = sorted.refused.iter().map(|error| &error.message).collect();
            assert_eq!(
                serde_json::json!([sorted.live, refused, sorted.undecided]),
                serde_json::json!([case["live"], case["refused"], case["undecided"]]),
                "{name}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_ends_the_wait_at_once() {
        let decisions = Decisions::default();
        let answer = decisions.confirm(Ok(r#"["a"]"#.into()), Legs::default());
        tokio::pin!(answer);
        let early = tokio::time::timeout(std::time::Duration::from_secs(1), &mut answer).await;
        assert!(early.is_err());
        let since = tokio::time::Instant::now();
        decisions.note_fills(["a"]);
        assert_eq!(answer.await.unwrap(), r#"["a"]"#);
        assert!(since.elapsed().is_zero());
    }
}
