//! Passive outcome reporting; native Job owns every dispatch decision.
use super::*;
use safe_cex_engine::write_plan::{AppliedEffect, Element, ElementResult, WritePlan};

pub(super) struct Journals {
    plan: WritePlan,
    next: usize,
    /// The row of each order a cancel names, so a dropped or added step moves no other's.
    cancels: HashMap<String, usize>,
    markets: HashMap<String, String>,
}

/// A cascade's reads and leg cancels are reported through its notes, not rows.
fn count(call: &Call) -> usize {
    match call {
        Call::Read { .. }
        | Call::ReadMode
        | Call::Reprove { .. }
        | Call::Cancel {
            link: Some(cascade::Link::Leg(..)),
            ..
        } => 0,
        Call::Replace { .. } => 2,
        Call::Cancel { ids, .. } => ids.len().max(1),
        _ => 1,
    }
}

/// The one order the command names for this cancel.
fn cancels_one(call: &Call) -> Option<&str> {
    match call {
        Call::Cancel {
            link: Some(cascade::Link::Leg(..)),
            ..
        } => None,
        Call::Cancel { ids, .. } => match ids.as_slice() {
            [id] => Some(id),
            _ => None,
        },
        _ => None,
    }
}

fn elements(step: &Step, start: usize) -> Vec<Element> {
    let client = step
        .receipts
        .iter()
        .find(|receipt| receipt.kind == OrderIdentityKind::ClientOrderId)
        .map(|receipt| receipt.identity.clone());
    (0..count(&step.call))
        .map(|row| Element {
            index: start + row,
            client_order_id: if matches!(step.call, Call::Replace { .. }) && row == 0 {
                None
            } else {
                client.clone()
            },
            role: step.role,
        })
        .collect()
}

fn applied(
    effect: AppliedEffect,
    target: Option<String>,
    position: Option<String>,
) -> ElementResult {
    ElementResult::Applied {
        effect,
        target_order_id: target,
        position_key: position,
    }
}

fn failed(error: &VenueError) -> ElementResult {
    let mut error = error.clone();
    error.elements = None;
    match error.outcome {
        Some(Outcome::NotSent | Outcome::Rejected) => ElementResult::NotSent {
            error: Some(Box::new(error)),
        },
        _ => ElementResult::Unknown {
            error: Box::new(error.outcome(Outcome::Unknown)),
        },
    }
}

fn results(
    call: &Call,
    result: &Result<Vec<String>, VenueError>,
    canceled: bool,
) -> Vec<ElementResult> {
    match (call, result) {
        (Call::Replace { old_id }, result) => {
            let cancel = if canceled {
                applied(AppliedEffect::Cancel, Some(old_id.clone()), None)
            } else {
                ElementResult::Unknown {
                    error: Box::new(unknown("Replacement cancellation is unproven")),
                }
            };
            let replacement = match result {
                Ok(ids) => ElementResult::Placed {
                    order_ids: ids.clone(),
                },
                Err(error) => failed(error),
            };
            vec![cancel, replacement]
        }
        (Call::Cancel { ids, symbol, .. }, Ok(_)) => {
            if ids.is_empty() {
                vec![applied(AppliedEffect::Cancel, None, Some(symbol.clone()))]
            } else {
                ids.iter()
                    .map(|id| applied(AppliedEffect::Cancel, Some(id.clone()), None))
                    .collect()
            }
        }
        (Call::Amend { id, .. }, Ok(_)) => {
            vec![applied(AppliedEffect::Amend, Some(id.clone()), None)]
        }
        (Call::Leverage { symbol, side, .. }, Ok(_)) => vec![applied(
            AppliedEffect::Settings,
            None,
            Some(format!(
                "{symbol}:{}",
                match side {
                    Some(PositionSide::Long) => "LONG",
                    Some(PositionSide::Short) => "SHORT",
                    None => "BOTH",
                }
            )),
        )],
        (Call::Margin { symbol, .. }, Ok(_)) => {
            vec![applied(AppliedEffect::Settings, None, Some(symbol.clone()))]
        }
        (Call::Mode { .. }, Ok(_)) => vec![applied(AppliedEffect::Settings, None, None)],
        // Reads have no rows (`count`), so `settle` never asks for them.
        (Call::Read { .. } | Call::ReadMode | Call::Reprove { .. }, Ok(_)) => Vec::new(),
        (Call::Place, Ok(ids)) => vec![ElementResult::Placed {
            order_ids: ids.clone(),
        }],
        (Call::Cancel { ids, .. }, Err(error)) => {
            (0..ids.len().max(1)).map(|_| failed(error)).collect()
        }
        (_, Err(error)) => vec![failed(error)],
    }
}

impl Journals {
    pub(super) fn new(steps: &VecDeque<Step>) -> Self {
        let mut rows = Vec::new();
        let mut cancels = HashMap::new();
        for step in steps {
            if let Some(id) = cancels_one(&step.call) {
                cancels.insert(id.to_owned(), rows.len());
            }
            rows.extend(elements(step, rows.len()));
        }
        Self {
            plan: WritePlan::new(rows),
            next: 0,
            cancels,
            markets: steps
                .iter()
                .filter(|step| matches!(step.call, Call::Place))
                .filter_map(|step| {
                    Some((
                        step.params.text_value("clientOrderId")?.to_owned(),
                        step.params.text_value("symbol")?.to_owned(),
                    ))
                })
                .collect(),
        }
    }

    pub(super) fn begin(&mut self, step: &Step) -> usize {
        let start = self.row(&step.call, self.next);
        self.next = start + count(&step.call);
        self.record_failure(start, &step.call, unknown(UNKNOWN_WORDS));
        start
    }

    fn row(&self, call: &Call, next: usize) -> usize {
        let own = cancels_one(call).and_then(|id| self.cancels.get(id));
        own.copied().unwrap_or(next)
    }

    /// `id`'s cancel is never sent.
    pub(super) fn withhold(&mut self, id: &str, error: &VenueError) {
        if let Some(row) = self.cancels.get(id) {
            let _ = self.plan.record(*row, failed(error));
        }
    }

    /// `id`, which BingX called gone, ended like this by its own row.
    pub(super) fn ended(&mut self, id: &str, end: OrderEnd, symbol: &str) {
        let result = match end {
            OrderEnd::Cancelled => applied(AppliedEffect::Cancel, Some(id.to_owned()), None),
            OrderEnd::Filled(amount) => failed(&already_filled(symbol, amount)),
            OrderEnd::Triggered => return,
        };
        if let Some(row) = self.cancels.get(id) {
            let _ = self.plan.record(*row, result);
        }
    }

    pub(super) fn settle(
        &mut self,
        request: &Request,
        result: &Result<Vec<String>, VenueError>,
        canceled: bool,
    ) {
        if count(&request.call) == 0 {
            return;
        }
        for (offset, result) in results(&request.call, result, canceled)
            .into_iter()
            .enumerate()
        {
            let _ = self.plan.record(request.write + offset, result);
        }
    }

    pub(super) fn record_failure(&mut self, start: usize, call: &Call, mut error: VenueError) {
        error.elements = None;
        for index in start..start + count(call) {
            let _ = self.plan.record(index, failed(&error));
        }
    }

    pub(super) fn failure(&self, mut error: VenueError) -> VenueError {
        error.presents = true;
        self.plan.attach(error)
    }

    /// A placement with this client ID was sent and its outcome isn't proven yet.
    pub(super) fn unresolved(&self, client: &str) -> bool {
        self.plan.outcomes().iter().any(|row| {
            row.element.client_order_id.as_deref() == Some(client)
                && matches!(row.result, ElementResult::Unknown { .. })
        })
    }

    pub(super) fn market(&self, client: &str) -> Option<&str> {
        self.markets.get(client).map(String::as_str)
    }

    pub(super) fn unresolved_clients(&self) -> impl Iterator<Item = String> {
        self.plan.outcomes().into_iter().filter_map(|row| {
            matches!(row.result, ElementResult::Unknown { .. })
                .then_some(row.element.client_order_id)
                .flatten()
        })
    }

    /// Some call was sent and its outcome isn't proven yet.
    pub(super) fn any_unresolved(&self) -> bool {
        self.plan
            .outcomes()
            .iter()
            .any(|row| matches!(row.result, ElementResult::Unknown { .. }))
    }

    pub(super) fn placed_count(&self, end: usize) -> usize {
        self.plan.outcomes().into_iter().take(end).filter(|row| {
            matches!(&row.result, ElementResult::Placed { order_ids } if !order_ids.is_empty())
        }).count()
    }

    /// This journal with `steps`, not yet begun, recorded as never sent.
    pub(super) fn with_unsent(&self, steps: &[&Step], error: &VenueError) -> WritePlan {
        let outcomes = self.plan.outcomes();
        let mut plan = WritePlan::new(outcomes.iter().map(|row| row.element.clone()).collect());
        for (index, row) in outcomes.into_iter().enumerate() {
            let _ = plan.record(index, row.result);
        }
        let mut next = self.next;
        for step in steps {
            let start = self.row(&step.call, next);
            next = start + count(&step.call);
            for index in start..next {
                let _ = plan.record(index, failed(error));
            }
        }
        plan
    }

    pub(super) fn evidence(
        &self,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        evidence.write_plan(&self.plan);
    }
}
