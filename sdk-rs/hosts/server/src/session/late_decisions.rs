//! A DELEGATED placement is answered once its venue has taken or refused every order (TEAL-1287).
use super::*;
use safe_cex_algos::decisions::{DECISION_WAIT_MS, DecisionLog, Legs, decides_after_answer};
use safe_cex_engine::error::{Partial, VenueError};
use tokio::time::Instant;

const WAIT: std::time::Duration = std::time::Duration::from_millis(DECISION_WAIT_MS);

/// Which orders of the engine command `command` are stops or targets, where `venue` needs it.
pub(super) fn legs(venue: &str, command: &Value) -> Legs {
    if !decides_after_answer(venue) || command["op"] != "placeOrders" {
        return Legs::default();
    }
    serde_json::from_value::<Vec<_>>(command["orders"].clone())
        .map_or_else(|_| Legs::default(), |orders| Legs::new(&orders))
}

/// [`legs`] of a typed command.
pub(super) fn legs_of(venue: &str, command: &safe_cex_engine::Command) -> Legs {
    if decides_after_answer(venue) {
        Legs::of(command)
    } else {
        Legs::default()
    }
}

/// An answer that waits for its orders' decisions.
struct Held {
    command: u32,
    ids: Vec<String>,
    legs: Legs,
    /// The answer's own error, when only some of its orders got through.
    failure: Option<VenueError>,
    notice: Value,
    until: Instant,
}

/// A refusal's error text, kept back because a placement's receipt may tell it.
struct Refusal {
    id: String,
    notice: Value,
    until: Instant,
}

/// One client's placements on a venue that decides after its answer.
pub(super) struct LateDecisions {
    applies: bool,
    log: DecisionLog,
    held: Vec<Held>,
    /// Relayed as soon as no receipt can tell them, or when their time is up.
    refusals: Vec<Refusal>,
}

impl LateDecisions {
    pub(super) fn new(venue: &str) -> Self {
        Self {
            applies: decides_after_answer(venue),
            log: DecisionLog::default(),
            held: Vec::new(),
            refusals: Vec::new(),
        }
    }

    /// When the first waiting answer or refusal is due whatever the venue has said.
    pub(super) fn deadline(&self) -> Option<Instant> {
        // A held answer's own refusal goes when that answer does.
        let refusals = self.refusals.iter().filter(|kept| !self.is_held(&kept.id));
        self.held
            .iter()
            .map(|held| held.until)
            .chain(refusals.map(|kept| kept.until))
            .min()
    }

    /// Hears the fills a frame carries; false when it has none.
    pub(super) fn receive_fills(
        &mut self,
        out: &Out,
        name: &str,
        frame: &[u8],
        pending: &Arc<Mutex<HashMap<u32, Pending>>>,
    ) -> bool {
        if !self.applies {
            return false;
        }
        let fills = safe_cex_engine::wire::fills(frame).unwrap_or_default();
        for fill in &fills {
            self.log.note_fill(&fill.order_id);
        }
        if !fills.is_empty() {
            self.settle(out, name, pending);
        }
        !fills.is_empty()
    }

    /// Relays `notice`, unless it answers a placement the venue has yet to decide.
    pub(super) fn receive(
        &mut self,
        out: &Out,
        name: &str,
        notice: Value,
        pending: &Arc<Mutex<HashMap<u32, Pending>>>,
    ) {
        if !self.applies {
            return notice_to_msg(out, name, &notice, pending);
        }
        if notice["type"] == "event" {
            let field = |field: &str| event_field(&notice, field);
            let code = notice["code"].as_str().unwrap_or("");
            let decided = self
                .log
                .note(code, notice["message"].as_str().unwrap_or(""), field);
            match field("orderId").filter(|_| decided && refusal_is_shown(&notice)) {
                Some(id) if self.is_held(&id) || self.awaits_answer(pending) => {
                    out.send(envelope::msg(name, "engine-event", notice.clone()));
                    self.refusals.push(Refusal {
                        id,
                        notice,
                        until: Instant::now() + WAIT,
                    });
                }
                _ => notice_to_msg(out, name, &notice, pending),
            }
        } else if let Some(held) = placement_answer(&notice, pending) {
            // The venue's answer, stamped now: the decision is a later stage of its own.
            if let Some(audit) = pending
                .lock()
                .unwrap()
                .get_mut(&held.command)
                .and_then(|waiting| waiting.audit.as_mut())
            {
                audit.stages.responded = Some(std::time::Instant::now());
            }
            self.held.push(held);
        } else {
            notice_to_msg(out, name, &notice, pending);
        }
        self.settle(out, name, pending);
    }

    /// Sends every answer that is decided or overdue.
    pub(super) fn settle(
        &mut self,
        out: &Out,
        name: &str,
        pending: &Arc<Mutex<HashMap<u32, Pending>>>,
    ) {
        let now = Instant::now();
        let mut index = 0;
        while let Some(held) = self.held.get(index) {
            let due = held.until <= now;
            let Some(result) = (self.log).result(&held.ids, &held.legs, held.failure.as_ref(), due)
            else {
                index += 1;
                continue;
            };
            let held = self.held.remove(index);
            let notice = match result {
                Ok(()) => held.notice,
                Err(error) => {
                    let is_refused = held.ids.iter().any(|id| self.log.refused(id));
                    decided_notice(&held, error, is_refused)
                }
            };
            // Only a refusal the receipt tells is dropped: a partly filled order reads as placed.
            self.refusals
                .retain(|kept| !(held.ids.contains(&kept.id) && self.log.refused(&kept.id)));
            notice_to_msg(out, name, &notice, pending);
        }
        let waits = self.awaits_answer(pending);
        for kept in std::mem::take(&mut self.refusals) {
            if self.is_held(&kept.id) || (waits && now < kept.until) {
                self.refusals.push(kept);
            } else {
                relay_refusal(out, name, &kept.notice);
            }
        }
    }

    /// The account dropped this client: no receipt will tell the refusals still kept.
    pub(super) fn close(&mut self, out: &Out, name: &str) {
        for kept in std::mem::take(&mut self.refusals) {
            relay_refusal(out, name, &kept.notice);
        }
    }

    fn is_held(&self, id: &String) -> bool {
        self.held.iter().any(|held| held.ids.contains(id))
    }

    /// Whether a placement is yet to be answered: until then, any order may be one of its own.
    fn awaits_answer(&self, pending: &Mutex<HashMap<u32, Pending>>) -> bool {
        pending.lock().unwrap().iter().any(|(command, pending)| {
            is_placement(pending) && !self.held.iter().any(|held| held.command == *command)
        })
    }
}

/// `held`'s answer as the error its orders came to.
fn decided_notice(held: &Held, error: VenueError, is_refused: bool) -> Value {
    let mut detail = held.notice["detail"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    detail.remove("partial");
    // These rows called the refused orders placed.
    if is_refused {
        detail.remove("elements");
    }
    if let Value::Object(told) = json!(error) {
        detail.extend(told);
    }
    json!({"type": "done", "command": held.command, "error": error.message, "detail": detail})
}

/// A placement whose receipt says whether the order is placed.
fn is_placement(pending: &Pending) -> bool {
    matches!(
        pending.reply,
        methods::Reply::Intent { .. }
            | methods::Reply::Action {
                kind: "place" | "close",
                ..
            }
    )
}

/// The answer of a placement whose orders the venue has taken, but not decided: all of them, or
/// those of a placement that failed part-way.
fn placement_answer(notice: &Value, pending: &Mutex<HashMap<u32, Pending>>) -> Option<Held> {
    if notice["type"] != "done" {
        return None;
    }
    let command = u32::try_from(notice["command"].as_u64()?).ok()?;
    let legs = pending
        .lock()
        .unwrap()
        .get(&command)
        .filter(|waiting| is_placement(waiting))?
        .legs
        .clone();
    let (ids, failure) = match crate::algos::completion(notice) {
        Ok(result) => (serde_json::from_str(&result).ok()?, None),
        Err(mut error) => {
            let detail = &notice["detail"];
            let ids: Vec<String> =
                serde_json::from_value(detail["partial"]["orderIds"].clone()).ok()?;
            // With counts attached, the `error` text is their JSON wrapper, not the reason.
            if let Some(reason) = detail["message"].as_str() {
                error.message = reason.to_owned();
            }
            error.partial = Some(Box::new(Partial {
                order_ids: ids.clone(),
                total: None,
                failed_index: None,
            }));
            (ids, Some(error))
        }
    };
    (!ids.is_empty()).then(|| Held {
        command,
        ids,
        legs,
        failure,
        notice: notice.clone(),
        until: Instant::now() + WAIT,
    })
}

#[cfg(test)]
#[path = "late_decisions_tests.rs"]
mod tests;
