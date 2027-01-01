//! Reads engine answers into the closed outcomes in `outcome.rs`. Anything that does not say
//! what happened is unknown.

use std::collections::HashMap;

use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, VenueError, says_closed};
use safe_cex_engine::model::{OrderSide, OrderType};
use safe_cex_engine::write_plan::{ElementResult, LegRole};
use serde::Deserialize;

use crate::outcome::{CancelOutcome, Placement};

/// What the venue said about the stop attached to an accepted level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopLeg {
    /// Accepted with the level or not mentioned. Neither proves that it exists.
    Unconfirmed,
    Refused,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Placed {
    /// `id` is `None` when the venue accepted the order without naming it.
    Accepted {
        id: Option<String>,
        stop: StopLeg,
        reason: String,
    },
    Failed {
        placement: Placement,
        reason: String,
    },
}

/// A refusal that says nothing about the order itself, so the same order can be sent again.
fn transient(error: &VenueError) -> bool {
    matches!(
        error.kind,
        Some(
            ErrorKind::RateLimited
                | ErrorKind::Network
                | ErrorKind::Timeout
                | ErrorKind::VenueUnavailable
        )
    ) || matches!(
        error.cause_code,
        Some(ErrorCause::OrderFenced | ErrorCause::StaleNonce)
    )
}

pub fn placement(error: &VenueError) -> Placement {
    let retryable = transient(error);
    match error.outcome {
        None | Some(Outcome::Unknown) => Placement::Unknown,
        Some(Outcome::NotSent) if error.kind == Some(ErrorKind::Timeout) => Placement::NeverLeft,
        Some(Outcome::NotSent) => Placement::NotSent { retryable },
        Some(Outcome::Rejected) if error.cause_code == Some(ErrorCause::PostOnlyWouldTake) => {
            Placement::PostOnlyCross
        }
        // The exchange itself said that it came too late (`Action already expired`).
        Some(Outcome::Rejected) if error.kind == Some(ErrorKind::Timeout) => Placement::Expired,
        Some(Outcome::Rejected) if retryable => Placement::NotSent { retryable: true },
        Some(Outcome::Rejected) => Placement::Rejected,
    }
}

/// The answer to one order sent alone, with or without an attached stop.
pub fn placed(result: Result<String, VenueError>) -> Placed {
    let error = match result {
        Ok(text) => {
            let ids = serde_json::from_str::<Vec<String>>(&text).unwrap_or_default();
            return Placed::Accepted {
                id: ids.into_iter().next(),
                stop: StopLeg::Unconfirmed,
                reason: String::new(),
            };
        }
        Err(error) => error,
    };
    let reason = error.message.clone();
    let rows = error.elements.as_deref().map_or(&[][..], |rows| rows);
    let entry = rows
        .iter()
        .find(|row| row.element.role == Some(LegRole::Entry));
    if let Some(ElementResult::Placed { order_ids }) = entry.map(|row| &row.result) {
        let refused = rows.iter().any(|row| {
            row.element.role == Some(LegRole::StopLoss)
                && matches!(&row.result, ElementResult::NotSent { error: Some(_) })
        });
        return Placed::Accepted {
            id: order_ids.first().cloned(),
            stop: if refused {
                StopLeg::Refused
            } else {
                StopLeg::Unconfirmed
            },
            reason,
        };
    }
    let placement = match entry.map(|row| &row.result) {
        Some(ElementResult::NotSent { error: Some(row) }) if row.outcome.is_some() => {
            placement(row)
        }
        // The rows never make an unknown command known by staying silent.
        _ => placement(&error),
    };
    // An order named by a failed command may rest.
    let named = error
        .partial
        .as_ref()
        .is_some_and(|partial| !partial.order_ids.is_empty());
    Placed::Failed {
        placement: if named { Placement::Unknown } else { placement },
        reason,
    }
}

/// What one cancel of `orders` orders says about each, in the order they were named. An accepted
/// one does not say how much of the order filled first, so it is read either way.
pub fn cancelled(result: Result<String, VenueError>, orders: usize) -> Vec<CancelOutcome> {
    let Err(error) = result else {
        return vec![CancelOutcome::Confirmed; orders];
    };
    let failed = |error: &VenueError| {
        if error.cause_code == Some(ErrorCause::OrderGone) {
            CancelOutcome::AlreadyEnded
        } else if says_closed(error) {
            CancelOutcome::EndedUnread
        } else if error.outcome == Some(Outcome::NotSent) {
            CancelOutcome::NotSent
        } else {
            CancelOutcome::Unconfirmed
        }
    };
    let own = |index| {
        let mut rows = error.elements.iter().flat_map(|rows| rows.iter());
        rows.find(|row| row.element.index == index)
            .map(|row| &row.result)
    };
    let outcome = |index| match own(index) {
        // The row only says that the cancel is unconfirmed. For one order the answer itself is about
        // that one, and says that it is no longer open.
        Some(ElementResult::Unknown { .. }) if orders == 1 => failed(&error),
        Some(ElementResult::Applied { .. }) => CancelOutcome::Confirmed,
        Some(ElementResult::NotSent { error: Some(own) }) => failed(own),
        Some(_) => CancelOutcome::Unconfirmed,
        // Without rows, only what never left is said of every order.
        None if orders == 1 || error.outcome == Some(Outcome::NotSent) => failed(&error),
        None => CancelOutcome::Unconfirmed,
    };
    (0..orders).map(outcome).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Open,
    Ended,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AttachedRow {
    pub id: String,
    pub client_order_id: Option<String>,
    pub price: f64,
    pub amount: f64,
}

/// What an order is for, to tell the grid's own from one the trader made of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Content {
    pub stop: bool,
    pub side: OrderSide,
    /// The trigger price of a stop.
    pub price: f64,
    pub amount: f64,
}

/// An order the venue found by our client ID.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub status: Status,
    pub filled: f64,
    /// `None` if the answer doesn't have all of it.
    pub content: Option<Content>,
    /// It has triggered, and its close has neither filled nor been refused yet.
    pub triggered: bool,
    /// The orders the venue lists as this one's own.
    pub attached: Vec<AttachedRow>,
    /// The client ID its stop was sent with, while no list has shown it. The stop may not exist.
    pub stop_client_id: Option<String>,
}

/// How much each order filled, by its ID.
pub fn fills_read(result: Result<String, VenueError>) -> Option<HashMap<String, f64>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        order_id: String,
        qty: f64,
    }
    let rows: Vec<Row> = serde_json::from_str(&result.ok()?).ok()?;
    let mut filled = HashMap::new();
    for row in rows {
        *filled.entry(row.order_id).or_default() += row.qty;
    }
    Some(filled)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Looked {
    Found(Found),
    /// The read worked and has no such order. That alone proves nothing: Hyperliquid can say so
    /// for seconds about an order that is there.
    Missing,
    /// The read failed, or its answer can't be read.
    Unclear,
}

pub fn looked_up(result: Result<String, VenueError>) -> Looked {
    #[derive(Deserialize)]
    struct Order {
        id: String,
        status: String,
        filled: f64,
        #[serde(rename = "type")]
        kind: Option<OrderType>,
        side: Option<OrderSide>,
        price: Option<f64>,
        amount: Option<f64>,
    }
    #[derive(Deserialize)]
    struct Answer {
        found: bool,
        #[serde(default)]
        order: Option<Order>,
        #[serde(default)]
        attached: Vec<AttachedRow>,
        #[serde(default)]
        triggered: bool,
        #[serde(default, rename = "attachedStopClientId")]
        stop_client_id: Option<String>,
    }
    let answer = result.ok();
    let Some(answer) = answer.and_then(|text| serde_json::from_str::<Answer>(&text).ok()) else {
        return Looked::Unclear;
    };
    if !answer.found {
        return Looked::Missing;
    }
    let Some(order) = answer.order else {
        return Looked::Unclear;
    };
    let status = match order.status.as_str() {
        "open" => Status::Open,
        "closed" | "canceled" => Status::Ended,
        _ => return Looked::Unclear,
    };
    let content = || {
        Some(Content {
            stop: order.kind? == OrderType::StopLoss,
            side: order.side?,
            price: order.price?,
            amount: order.amount?,
        })
    };
    Looked::Found(Found {
        content: content(),
        id: order.id,
        status,
        filled: order.filled,
        triggered: answer.triggered,
        attached: answer.attached,
        stop_client_id: answer.stop_client_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementOutcomes};

    fn error(outcome: Option<Outcome>, kind: Option<ErrorKind>) -> VenueError {
        VenueError {
            message: "no".into(),
            outcome,
            kind,
            ..Default::default()
        }
    }

    #[test]
    fn each_order_of_a_cancel_has_its_own_result() {
        use CancelOutcome::{AlreadyEnded, Confirmed, NotSent, Unconfirmed};
        use safe_cex_engine::write_plan::AppliedEffect;
        let gone = || VenueError {
            cause_code: Some(ErrorCause::OrderGone),
            ..error(Some(Outcome::Rejected), None)
        };
        let not_sent = |own| ElementResult::NotSent {
            error: Some(Box::new(own)),
        };
        let results = [
            ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: None,
                position_key: None,
            },
            not_sent(gone()),
            not_sent(error(Some(Outcome::NotSent), None)),
            not_sent(error(Some(Outcome::Rejected), None)),
            ElementResult::NotSent { error: None },
            ElementResult::Unknown {
                error: Box::new(error(Some(Outcome::Unknown), None)),
            },
        ];
        let rows = results.into_iter().enumerate();
        let rows = rows.map(|(index, result)| ElementOutcome {
            element: Element {
                index,
                client_order_id: None,
                role: None,
            },
            result,
        });
        let mixed = VenueError {
            elements: Some(Box::new(ElementOutcomes(rows.collect()))),
            ..error(None, None)
        };
        assert_eq!(
            cancelled(Err(mixed), 7),
            [
                Confirmed,
                AlreadyEnded,
                NotSent,
                Unconfirmed,
                Unconfirmed,
                Unconfirmed,
                // It has no row.
                Unconfirmed,
            ]
        );
        assert_eq!(cancelled(Ok("[]".into()), 2), [Confirmed; 2]);
        assert_eq!(cancelled(Err(gone()), 1), [AlreadyEnded]);
        assert_eq!(cancelled(Err(gone()), 2), [Unconfirmed; 2]);
        let refused = || Err(error(Some(Outcome::NotSent), None));
        assert_eq!(cancelled(refused(), 2), [NotSent; 2]);
        assert_eq!(cancelled(Err(error(None, None)), 2), [Unconfirmed; 2]);
    }

    #[test]
    fn a_busy_venue_is_a_retry_and_never_a_rejection() {
        for kind in [
            ErrorKind::RateLimited,
            ErrorKind::VenueUnavailable,
            ErrorKind::Network,
            ErrorKind::Timeout,
        ] {
            for outcome in [Outcome::NotSent, Outcome::Rejected] {
                // Too late has its own rules for stops: refused by the exchange (lead, 2026-12-31), or
                // never sent.
                let expected = match (outcome, kind) {
                    (Outcome::NotSent, ErrorKind::Timeout) => Placement::NeverLeft,
                    (Outcome::Rejected, ErrorKind::Timeout) => Placement::Expired,
                    _ => Placement::NotSent { retryable: true },
                };
                let answer = placement(&error(Some(outcome), Some(kind)));
                assert_eq!(answer, expected, "{kind:?} {outcome:?}");
            }
        }
        for cause in [ErrorCause::StaleNonce, ErrorCause::OrderFenced] {
            let error = error(Some(Outcome::NotSent), None).cause_code(cause);
            assert_eq!(placement(&error), Placement::NotSent { retryable: true });
        }
    }

    #[test]
    fn only_a_stated_outcome_is_known() {
        use Placement as P;
        let timeout = Some(ErrorKind::Timeout);
        assert_eq!(placement(&error(None, timeout)), P::Unknown);
        assert_eq!(
            placement(&error(Some(Outcome::Unknown), timeout)),
            P::Unknown
        );
        assert_eq!(
            placement(&error(Some(Outcome::NotSent), None)),
            P::NotSent { retryable: false }
        );
        assert_eq!(
            placement(&error(Some(Outcome::Rejected), Some(ErrorKind::Rejected))),
            P::Rejected
        );
        let cross = error(Some(Outcome::Rejected), None).cause_code(ErrorCause::PostOnlyWouldTake);
        assert_eq!(placement(&cross), P::PostOnlyCross);
    }

    fn rows(entry: ElementResult, stop: ElementResult) -> VenueError {
        let row = |index, role, result| ElementOutcome {
            element: Element {
                index,
                client_order_id: None,
                role: Some(role),
            },
            result,
        };
        VenueError {
            elements: Some(Box::new(ElementOutcomes(vec![
                row(0, LegRole::Entry, entry),
                row(1, LegRole::StopLoss, stop),
            ]))),
            ..error(Some(Outcome::Rejected), None)
        }
    }

    #[test]
    fn a_level_and_its_stop_are_read_separately() {
        let refused = || ElementResult::NotSent {
            error: Some(Box::new(error(Some(Outcome::Rejected), None))),
        };
        let accepted = || ElementResult::Placed {
            order_ids: vec!["7".into()],
        };
        let Placed::Accepted { id, stop, .. } = placed(Err(rows(accepted(), refused()))) else {
            panic!("the level was accepted");
        };
        assert_eq!((id.as_deref(), stop), (Some("7"), StopLeg::Refused));

        let unknown = ElementResult::Unknown {
            error: Box::new(error(Some(Outcome::Unknown), None)),
        };
        let Placed::Accepted { stop, .. } = placed(Err(rows(accepted(), unknown))) else {
            panic!("the level was accepted");
        };
        assert_eq!(stop, StopLeg::Unconfirmed);

        assert!(matches!(
            placed(Err(rows(refused(), refused()))),
            Placed::Failed {
                placement: Placement::Rejected,
                ..
            }
        ));
    }

    /// Hyperliquid said that the order is no longer open. Only how it ended is not known.
    #[test]
    fn an_order_that_is_no_longer_open_is_not_an_unconfirmed_cancel() {
        use safe_cex_engine::error::{already_filled, closed_unconfirmed};
        assert_eq!(cancelled(Ok("null".into()), 1), [CancelOutcome::Confirmed]);
        let filled = already_filled("BTC", None);
        assert_eq!(cancelled(Err(filled), 1), [CancelOutcome::AlreadyEnded]);
        for triggered in [true, false] {
            let closed = closed_unconfirmed("BTC", "Hyperliquid: gone", triggered);
            assert_eq!(
                cancelled(Err(closed.clone()), 1),
                [CancelOutcome::EndedUnread]
            );
            // As the engine sends it, with a row that says less.
            let row = ElementOutcome {
                element: Element {
                    index: 0,
                    client_order_id: None,
                    role: None,
                },
                result: ElementResult::Unknown {
                    error: Box::new(error(Some(Outcome::Unknown), None)),
                },
            };
            let sent = VenueError {
                elements: Some(Box::new(ElementOutcomes(vec![row]))),
                ..closed
            };
            assert_eq!(
                cancelled(Err(sent.clone()), 1),
                [CancelOutcome::EndedUnread]
            );
            assert_eq!(cancelled(Err(sent), 2), [CancelOutcome::Unconfirmed; 2]);
        }
        let lost = error(Some(Outcome::Unknown), Some(ErrorKind::Timeout));
        assert_eq!(cancelled(Err(lost), 1), [CancelOutcome::Unconfirmed]);
    }

    #[test]
    fn a_failed_read_is_not_one_that_finds_nothing() {
        for text in [
            r#"{"found":false,"definitive":false}"#,
            r#"{"found":false,"definitive":true}"#,
        ] {
            assert_eq!(looked_up(Ok(text.into())), Looked::Missing, "{text}");
        }
        for text in [r#"{"found":true}"#, "null"] {
            assert_eq!(looked_up(Ok(text.into())), Looked::Unclear, "{text}");
        }
        assert_eq!(looked_up(Err(VenueError::new("x"))), Looked::Unclear);
        let Looked::Found(found) = looked_up(Ok(
            r#"{"found":true,"order":{"id":"7","status":"open","filled":0.5},
                "attached":[{"id":"8","clientOrderId":"0x1","price":90,"amount":1}]}"#
                .into(),
        )) else {
            panic!("it is there");
        };
        assert_eq!((found.status, found.filled), (Status::Open, 0.5));
        assert_eq!(found.attached[0].id, "8");
    }
}
