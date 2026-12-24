use super::outcome::{Legs, call_outcome};
use super::{Action, Exec, Host, Pending, log, message_of, reply};
use serde_json::{Value, json};

pub(super) struct ExpiredOutcome {
    pub message: String,
    pub order_ids: Vec<Value>,
    pub error: Option<Value>,
    pub completed: bool,
    /// Proven for the whole command, not only for the reply `error` describes.
    pub nothing_sent: bool,
}

impl Exec {
    /// A waited-for first step is the only one begun: an `@` step leaves no `last`.
    pub(super) fn only_step_begun(&self, activity: (u64, usize), chain: Option<u64>) -> bool {
        activity.1 == 0
            && chain
                .and_then(|id| self.chains.get(&id))
                .is_some_and(|chain| chain.last.is_none())
    }

    pub(super) fn complete_expired(
        &mut self,
        mut pending: Pending,
        result: Result<Value, Value>,
        host: &mut impl Host,
    ) {
        if let Some(legs) = pending.legs.take() {
            pending.succeeded += usize::from(result.is_ok());
            self.complete_expired_legs(pending, legs, host);
            return;
        }
        let previous_successes = pending.succeeded;
        // A nuke sends many calls, and its error can drop an earlier unanswered one.
        let nothing_sent = result
            .as_ref()
            .err()
            .is_some_and(|error| call_outcome(error) == "notSent")
            && previous_successes == 0
            && pending.failed == 0
            && !pending.native_summary
            && self.only_step_begun(pending.activity, pending.chain);
        let confirmed = result.is_ok();
        pending.succeeded += usize::from(confirmed);
        let mut error = result.as_ref().err().cloned();
        let replacement = pending.actions.front().and_then(|action| match action {
            Action::Replacement { order, .. } => Some(order),
            _ => None,
        });
        let mut message = if let Some(order) = replacement {
            let symbol = order["symbol"].as_str().unwrap_or("unknown symbol");
            let detail = match &result {
                Ok(_) => {
                    "The exchange acknowledged cancelling the old stops. The replacement stop was not sent. The position may be unprotected."
                }
                Err(error) if error["outcome"] == "notSent" => {
                    "The old-stop cancellation and replacement stop were not sent."
                }
                Err(_) => {
                    "Cancelling the old stops was not confirmed. The replacement stop was not sent. The position may be unprotected."
                }
            };
            format!("{symbol}. {detail}")
        } else if let Some(cancel) = pending.unconfirmed_cancel.take() {
            let mut message = cancel.context(result.is_ok(), &host.snapshot());
            if error
                .as_ref()
                .is_some_and(|error| error["outcome"] == "notSent")
            {
                message.push_str(". The replacement was not sent");
            }
            if !confirmed || cancel.order["type"] == "take_profit_market" {
                message.push_str(". The position may be unprotected.");
            }
            if error.is_none() {
                error = Some(cancel.error);
            }
            message
        } else if let Err(error) = &result {
            if let Some(context) = &pending.failure_context {
                let context =
                    context.replace(super::UNPROTECTED, "the position may be unprotected");
                let explanation = match error["outcome"].as_str() {
                    Some("notSent") => " The replacement stop was not sent.",
                    Some("rejected") => " The exchange rejected the replacement stop.",
                    _ => "",
                };
                format!("{context}.{explanation}")
            } else {
                match error["outcome"].as_str() {
                    Some("notSent") => "The last request was not sent.",
                    Some("rejected") => "The exchange rejected the last request.",
                    _ => "The exchange did not confirm the last request.",
                }
                .into()
            }
        } else if pending.actions.is_empty() && !pending.success.is_empty() {
            let summary = pending.success_message();
            format!("The last request completed. {summary}")
        } else {
            "The last request completed.".into()
        };
        if let Err(error) = &result {
            message.push(' ');
            message.push_str(message_of(error));
        }
        if !pending.actions.is_empty() && replacement.is_none() {
            message.push_str(" Remaining requests for this step were not sent.");
        }
        if pending.failed > 0 {
            message.push_str(&format!(
                " {} earlier requests were not confirmed.",
                pending.failed
            ));
        }
        if previous_successes > 0 && (result.is_err() || !pending.actions.is_empty()) {
            message.push_str(&format!(
                " The exchange confirmed {previous_successes} earlier requests."
            ));
        }
        let order_ids = match pending.order_ids {
            Some(ids) => ids.into_iter().map(Value::String).collect(),
            None if pending.current_place => result
                .ok()
                .and_then(|ids| ids.as_array().cloned())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.finish_expired(
            pending.activity,
            pending.chain,
            &pending.req_id,
            ExpiredOutcome {
                message,
                order_ids,
                error,
                completed: confirmed && pending.failed == 0 && pending.actions.is_empty(),
                nothing_sent,
            },
            host,
        );
    }

    fn complete_expired_legs(&mut self, pending: Pending, legs: Legs, host: &mut impl Host) {
        // `finish_expired` lists the order IDs itself.
        let (settled, message) = legs.settle(false);
        let completed = settled.error.is_none();
        let nothing_sent =
            settled.nothing_sent() && self.only_step_begun(pending.activity, pending.chain);
        self.finish_expired(
            pending.activity,
            pending.chain,
            &pending.req_id,
            ExpiredOutcome {
                message: if completed {
                    format!("The last request completed. {}", pending.success_message())
                } else {
                    message
                },
                order_ids: settled.ids,
                error: settled.error,
                completed,
                nothing_sent,
            },
            host,
        );
    }

    pub(super) fn finish_expired(
        &mut self,
        activity: (u64, usize),
        chain: Option<u64>,
        req_id: &Option<Value>,
        outcome: ExpiredOutcome,
        host: &mut impl Host,
    ) {
        let ExpiredOutcome {
            message,
            order_ids,
            error,
            completed,
            nothing_sent,
        } = outcome;
        let skipped_steps = chain
            .and_then(|id| self.chains.remove(&id))
            .is_some_and(|chain| !chain.steps.is_empty());
        let success = completed && !skipped_steps;
        let mut message = format!("Command reached its time limit. {message}");
        if skipped_steps {
            if !message.ends_with(['.', '?', '!']) {
                message.push('.');
            }
            message.push_str(" Remaining command steps were not run.");
        }
        if !order_ids.is_empty() {
            let ids = order_ids
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            message.push_str(&format!(" Confirmed order IDs are {}.", ids.join(", ")));
        }
        // A partial ID is reconciliation evidence even when its venue
        // outcome or attribution to an individual order is still unknown.
        if let Some(ids) = error
            .as_ref()
            .and_then(|error| error["partialOrderIds"].as_array())
            && let ids = ids
                .iter()
                .filter(|id| !order_ids.contains(id))
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
            && !ids.is_empty()
        {
            message.push_str(&format!(" Check the status of orders {}.", ids.join(", ")));
        }
        if let Some(elements) = error
            .as_ref()
            .and_then(|error| error["elements"].as_array())
        {
            let cancelled: Vec<_> = elements
                .iter()
                .filter(|row| row["status"] == "applied" && row["effect"] == "cancel")
                .filter_map(|row| row["targetOrderId"].as_str())
                .collect();
            if !cancelled.is_empty() {
                message.push_str(&format!(
                    " Cancellation acknowledged for orders {}.",
                    cancelled.join(", ")
                ));
            }
            let placed: Vec<_> = elements
                .iter()
                .filter(|row| row["status"] == "placed")
                .filter_map(|row| row["orderIds"].as_array())
                .flatten()
                .filter(|id| !order_ids.contains(id))
                .filter_map(Value::as_str)
                .collect();
            if !placed.is_empty() {
                message.push_str(&format!(
                    " Placement confirmed for orders {}.",
                    placed.join(", ")
                ));
            }
        }
        log(host, req_id, &message);
        host.emit("error", json!(message));
        self.activities.complete(activity, !success, host);
        if let Some(chain) = chain {
            self.activities.dispatched(chain, !success, host);
            let mut result = json!({"handled":true,"success":success});
            if !success {
                result["error"] = json!(message);
                result["errorReported"] = json!(true);
                if let Some(mut error) = error {
                    // This error describes one reply. Alone it cannot prove
                    // the whole expired command is safe to retry.
                    if !nothing_sent && let Some(fields) = error.as_object_mut() {
                        fields.insert("outcome".into(), json!("unknown"));
                    }
                    result["errorDetails"] = error;
                }
            }
            if !order_ids.is_empty() {
                result["data"] = json!({"orderIds":order_ids});
            }
            reply(host, req_id, result);
        }
    }
}
