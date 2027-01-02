//! Orders left out of a batch that also closes a position, when one of its opening orders is below
//! the market's minimum (TEAL-1400): the rest goes to the venue, and the command's answer says
//! which orders were not sent.
use crate::error::{ErrorKind, Outcome, VenueError};
use crate::model::{OrderType, PlaceOrderOpts};
use crate::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult, LegRole,
};
use crate::{CommandId, UNKNOWN_OUTCOME_TEXT};

#[derive(Default)]
pub(crate) struct HeldOpenings(Vec<Held>);

pub(crate) struct Held {
    command: CommandId,
    /// Why the orders were not sent, as the caller reads it.
    reason: String,
    /// Every order of the batch in the caller's order.
    elements: Vec<Element>,
    /// The places of those not sent, ascending.
    unsent: Vec<usize>,
}

impl HeldOpenings {
    pub(crate) fn keep(&mut self, held: Option<Held>) {
        self.0.extend(held);
    }

    /// Whether orders of `command` were already left out.
    pub(crate) fn has(&self, command: Option<CommandId>) -> bool {
        self.0.iter().any(|held| Some(held.command) == command)
    }

    #[cfg(all(test, feature = "order-locks"))]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The answer the caller gets for `command`: its own, unless some of its orders were held.
    #[inline(never)]
    pub(crate) fn finish(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
    ) -> Result<String, VenueError> {
        let Some(at) = self.0.iter().position(|held| held.command == command) else {
            return result;
        };
        Err(self.0.swap_remove(at).answer(result))
    }
}

impl Held {
    /// Takes `unsent` out of `orders`.
    #[inline(never)]
    pub(crate) fn take(
        command: CommandId,
        orders: &mut Vec<PlaceOrderOpts>,
        reason: String,
        unsent: Vec<usize>,
    ) -> Self {
        let elements = orders
            .iter()
            .enumerate()
            .map(|(index, order)| Element {
                index,
                client_order_id: order.client_order_id.clone(),
                role: Some(match order.kind {
                    OrderType::StopLoss => LegRole::StopLoss,
                    OrderType::TakeProfit => LegRole::TakeProfit,
                    OrderType::TrailingStopLoss => LegRole::Other,
                    _ if order.reduce_only == Some(true) || order.close == Some(true) => {
                        LegRole::Other
                    }
                    _ => LegRole::Entry,
                }),
            })
            .collect();
        let mut index = 0;
        orders.retain(|_| {
            index += 1;
            !unsent.contains(&(index - 1))
        });
        Self {
            command,
            reason,
            elements,
            unsent,
        }
    }

    /// Where the orders at `places` are once those not sent are gone.
    pub(crate) fn places_left(&self, places: &[usize]) -> Vec<usize> {
        let sent = places.iter().filter(|place| !self.holds(**place));
        sent.map(|place| place - self.unsent.iter().filter(|unsent| *unsent < place).count())
            .collect()
    }

    /// Whether the caller's order at `index` was not sent.
    pub(crate) fn holds(&self, index: usize) -> bool {
        self.unsent.contains(&index)
    }

    fn answer(self, result: Result<String, VenueError>) -> VenueError {
        let Self {
            reason,
            elements,
            unsent,
            ..
        } = self;
        let total = elements.len();
        let sent: Vec<usize> = (0..total).filter(|index| !unsent.contains(index)).collect();
        // What became of each order that was sent, and of every one the answer does not tell apart.
        let (mut error, outcomes, untold): (VenueError, Vec<ElementResult>, ElementResult) =
            match result {
                Ok(answer) => {
                    let ids: Vec<String> = serde_json::from_str(&answer).unwrap_or_default();
                    let placed = |order_ids: &[String]| ElementResult::Placed {
                        order_ids: order_ids.to_vec(),
                    };
                    let outcomes = if ids.len() == sent.len() {
                        ids.chunks(1).map(placed).collect()
                    } else if sent.len() == 1 && !ids.is_empty() {
                        vec![placed(&ids)]
                    } else {
                        Vec::new()
                    };
                    let exits = sent.iter().all(|index| {
                        matches!(
                            elements[*index].role,
                            Some(LegRole::StopLoss | LegRole::TakeProfit)
                        )
                    });
                    let untold = if ids.is_empty() && exits {
                        // A position's own stop or take profit is accepted without an ID.
                        ElementResult::Applied {
                            effect: AppliedEffect::PositionTrigger,
                            target_order_id: None,
                            position_key: None,
                        }
                    } else {
                        unknown(VenueError::new(UNKNOWN_OUTCOME_TEXT))
                    };
                    let mut error =
                        VenueError::new(format!("{reason} The other orders were sent."))
                            .kind(ErrorKind::InvalidInput)
                            .partial_ids(&ids);
                    if let Some(partial) = &mut error.partial {
                        partial.total = Some(total);
                    }
                    (error, outcomes, untold)
                }
                Err(mut error) => {
                    let rows = (error.elements.take()).filter(|rows| rows.len() == sent.len());
                    let own = VenueError {
                        partial: None,
                        ..error.clone()
                    };
                    let untold = match error.outcome {
                        Some(Outcome::NotSent | Outcome::Rejected) if error.partial.is_none() => {
                            ElementResult::NotSent {
                                error: Some(Box::new(own)),
                            }
                        }
                        _ => unknown(own),
                    };
                    error.message = format!("{reason} {}", error.message);
                    if let Some(partial) = &mut error.partial {
                        partial.total = Some(total);
                        partial.failed_index = partial
                            .failed_index
                            .and_then(|index| sent.get(index).copied());
                    }
                    let outcomes = rows.map_or_else(Vec::new, |rows| {
                        rows.0.into_iter().map(|row| row.result).collect()
                    });
                    (error, outcomes, untold)
                }
            };
        let refused = VenueError::new(reason)
            .kind(ErrorKind::InvalidInput)
            .outcome(Outcome::NotSent);
        let mut outcomes = outcomes.into_iter();
        let rows = elements.into_iter().map(|element| {
            let result = if unsent.contains(&element.index) {
                ElementResult::NotSent {
                    error: Some(Box::new(refused.clone())),
                }
            } else {
                outcomes.next().unwrap_or_else(|| untold.clone())
            };
            ElementOutcome { element, result }
        });
        error.elements = Some(Box::new(ElementOutcomes(rows.collect())));
        error
    }
}

fn unknown(error: VenueError) -> ElementResult {
    ElementResult::Unknown {
        error: Box::new(error.outcome(Outcome::Unknown)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(kind: &str) -> PlaceOrderOpts {
        serde_json::from_str(&format!(
            r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":1,"price":90}}"#
        ))
        .unwrap()
    }

    /// A close, two opening orders and a stop: the two in the middle are held.
    fn held() -> (HeldOpenings, Vec<PlaceOrderOpts>) {
        let mut orders = ["market", "limit", "limit", "stop_market"]
            .map(order)
            .to_vec();
        let mut held = HeldOpenings::default();
        held.keep(Some(Held::take(
            7,
            &mut orders,
            "Too small.".into(),
            vec![1, 2],
        )));
        (held, orders)
    }

    fn sent(error: &VenueError) -> Vec<bool> {
        let rows = error.elements.as_ref().unwrap();
        assert!(rows.iter().map(|row| row.element.index).eq(0..rows.len()));
        rows.iter()
            .map(|row| matches!(row.result, ElementResult::Placed { .. }))
            .collect()
    }

    #[test]
    fn a_sized_order_keeps_its_place_once_others_are_left_out() {
        let (held, _) = held();
        assert_eq!(
            held.0[0].places_left(&[0, 1, 3]),
            [0, 1],
            "1 and 2 are gone"
        );
        assert_eq!(held.0[0].places_left(&[2]), [0_usize; 0]);
    }

    #[test]
    fn the_answer_names_the_orders_that_were_not_sent() {
        let (mut held, orders) = held();
        let kinds: Vec<_> = orders.iter().map(|order| order.kind).collect();
        assert_eq!(kinds, [OrderType::Market, OrderType::StopLoss]);
        assert_eq!(held.finish(8, Ok("[]".into())), Ok("[]".into()));
        let error = held.finish(7, Ok(r#"["a","b"]"#.into())).unwrap_err();
        assert_eq!(error.message, "Too small. The other orders were sent.");
        assert_eq!(error.outcome, None, "some orders went out");
        assert_eq!(sent(&error), [true, false, false, true]);
        let partial = error.partial.unwrap();
        assert_eq!(partial.order_ids, ["a", "b"]);
        // Two orders were not sent, so no single index names them: the rows do.
        assert_eq!((partial.total, partial.failed_index), (Some(4), None));
        assert_eq!(held.finish(7, Ok("[]".into())), Ok("[]".into()), "once");
    }

    #[test]
    fn a_failure_of_the_orders_that_were_sent_keeps_its_own_facts() {
        let (mut queue, _) = held();
        let refused = VenueError::new("Venue said no.")
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected);
        let error = queue.finish(7, Err(refused)).unwrap_err();
        assert_eq!(error.message, "Too small. Venue said no.");
        assert_eq!(error.outcome, Some(Outcome::Rejected));

        // The close went out and its stop did not: both keep their place in the caller's batch.
        let (mut queue, _) = held();
        let ids = ["a".to_owned()];
        let mut half = VenueError::new("Stop refused.").partial(&ids, 2, 1);
        let element = |index| Element {
            index,
            client_order_id: None,
            role: None,
        };
        half.elements = Some(Box::new(ElementOutcomes(vec![
            ElementOutcome {
                element: element(0),
                result: ElementResult::Placed {
                    order_ids: ids.to_vec(),
                },
            },
            ElementOutcome {
                element: element(1),
                result: ElementResult::NotSent { error: None },
            },
        ])));
        let error = queue.finish(7, Err(half)).unwrap_err();
        assert_eq!(sent(&error), [true, false, false, false]);
        assert_eq!(error.partial.unwrap().failed_index, Some(3));
    }

    /// `n`ot sent, placed, applied or `?`, in the caller's order, each unsent one naming its reason.
    fn told(error: &VenueError) -> String {
        let rows = &error.elements.as_ref().unwrap().0;
        assert!(rows.iter().map(|row| row.element.index).eq(0..rows.len()));
        rows.iter()
            .map(|row| match &row.result {
                ElementResult::NotSent { error } => {
                    assert!(
                        error
                            .as_ref()
                            .is_some_and(|error| !error.message.is_empty())
                    );
                    'n'
                }
                ElementResult::Placed { order_ids } => {
                    assert!(!order_ids.is_empty(), "a host drops every row otherwise");
                    'p'
                }
                ElementResult::Applied { .. } => 'a',
                ElementResult::Unknown { error } => {
                    assert_eq!(error.outcome, Some(Outcome::Unknown));
                    '?'
                }
            })
            .collect()
    }

    #[test]
    fn every_order_has_its_own_outcome_whatever_the_answer() {
        let failed = |outcome: Option<Outcome>| {
            let mut error = VenueError::new("No answer.");
            error.outcome = outcome;
            error
        };
        let ids = ["a".to_owned()];
        for (answer, wanted) in [
            (Err(failed(Some(Outcome::Unknown))), "?nn?"),
            (Err(failed(None)), "?nn?"),
            (Err(failed(Some(Outcome::Rejected))), "nnnn"),
            (Err(failed(Some(Outcome::NotSent))), "nnnn"),
            // Something was accepted, and the answer does not say which order it was.
            (
                Err(failed(Some(Outcome::Rejected)).partial_ids(&ids)),
                "?nn?",
            ),
            (Ok(r#"["a","b"]"#.to_owned()), "pnnp"),
            (Ok(r#"["a"]"#.to_owned()), "?nn?"),
            (Ok(r#"["a","b","c"]"#.to_owned()), "?nn?"),
            (Ok("[]".to_owned()), "?nn?"),
        ] {
            let (mut queue, _) = held();
            let said = format!("{answer:?}");
            let error = queue.finish(7, answer).unwrap_err();
            assert_eq!(told(&error), wanted, "{said}");
            let rows = &error.elements.as_ref().unwrap().0;
            for row in &rows[1..3] {
                let ElementResult::NotSent { error: Some(error) } = &row.result else {
                    panic!("{said}");
                };
                assert_eq!(error.message, "Too small.");
                assert_eq!(error.outcome, Some(Outcome::NotSent));
            }
        }
    }

    #[test]
    fn a_position_stop_accepted_without_an_id_is_not_in_doubt() {
        let mut orders = ["limit", "stop_market"].map(order).to_vec();
        let mut queue = HeldOpenings::default();
        let held = Held::take(7, &mut orders, "Too small.".into(), vec![0]);
        queue.keep(Some(held));
        let error = queue.finish(7, Ok("[]".into())).unwrap_err();
        assert_eq!(told(&error), "na");
    }
}
