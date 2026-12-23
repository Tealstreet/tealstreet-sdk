//! What a command of several requests can say about all of them.
use crate::message_of;
use safe_cex_engine::bracket_link::UNCONFIRMED_ORDER;
use serde_json::{Value, json};

/// What one error proves about its call: `notSent` and `rejected` only when no part of it
/// took effect or is unsettled.
pub(crate) fn call_outcome(error: &Value) -> &'static str {
    let effects = error["partialOrderIds"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty())
        || error["partialOrderCount"].as_u64().is_some_and(|n| n > 0)
        || error["protection"].is_string()
        || error["elements"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["status"] != "notSent"));
    match error["outcome"].as_str() {
        Some("notSent") if !effects => "notSent",
        Some("rejected") if !effects => "rejected",
        _ => "unknown",
    }
}

/// Every request's answer as one result, in the engine's own batch error format.
pub(crate) struct Settled {
    pub ids: Vec<Value>,
    pub placed: usize,
    pub refused: usize,
    pub unconfirmed: usize,
    /// Order IDs a failed request still named.
    pub named: Vec<Value>,
    pub error: Option<Value>,
}

/// `amended[index]` is the order a request moved: an accepted amend creates no order.
/// `settleOrders` in `packages/cli-core/src/order/orderOutcome.ts` is the twin; change both together.
pub(crate) fn settle(results: Vec<Result<Value, Value>>, amended: &[Value]) -> Settled {
    let total = results.len();
    let mut settled = Settled {
        ids: Vec::new(),
        placed: 0,
        refused: 0,
        unconfirmed: 0,
        named: Vec::new(),
        error: None,
    };
    let mut failures = Vec::new();
    let mut elements = Vec::with_capacity(total);
    let mut without_id = 0;
    for (index, result) in results.into_iter().enumerate() {
        match result {
            Ok(_) if amended.get(index).is_some() => {
                settled.placed += 1;
                let mut row = json!({"index":index,"status":"applied","effect":"amend"});
                if amended[index].is_string() {
                    row["targetOrderId"] = amended[index].clone();
                }
                elements.push(row);
            }
            Ok(value) => {
                settled.placed += 1;
                let ids = value.as_array().cloned().unwrap_or_default();
                without_id += usize::from(ids.is_empty());
                elements.push(json!({"index":index,"status":"placed","orderIds":ids}));
                settled.ids.extend(ids);
            }
            Err(error) => {
                let unknown = call_outcome(&error) == "unknown";
                if unknown {
                    settled.unconfirmed += 1;
                } else {
                    settled.refused += 1;
                }
                for id in error["partialOrderIds"].as_array().into_iter().flatten() {
                    if !settled.named.contains(id) {
                        settled.named.push(id.clone());
                    }
                }
                elements.push(json!({
                    "index": index,
                    "status": if unknown { "unknown" } else { "notSent" },
                    "error": element_error(&error),
                }));
                failures.push((index, error));
            }
        }
    }
    if failures.is_empty() {
        return settled;
    }
    // Reads as the least certain failure, never as whichever request came first.
    let (worst, (index, mut error)) = ["unknown", "rejected", "notSent"]
        .into_iter()
        .find_map(|outcome| {
            let failure = failures.iter().find(|(_, e)| call_outcome(e) == outcome)?;
            Some((outcome, failure.clone()))
        })
        .expect("a failed request");
    // An accepted request was sent, so the command as a whole never reads `notSent`.
    let outcome = if settled.placed > 0 && worst == "notSent" {
        "rejected"
    } else {
        worst
    };
    if !error.is_object() {
        error = json!({"message": message_of(&error)});
    }
    error["outcome"] = json!(outcome);
    error["totalOrderCount"] = json!(total);
    error["failedOrderIndex"] = json!(index);
    let mut known = settled.ids.clone();
    known.extend(
        settled
            .named
            .iter()
            .filter(|id| !settled.ids.contains(id))
            .cloned(),
    );
    error["partialOrderCount"] = json!(known.len() + without_id);
    error["partialOrderIds"] = json!(known);
    if without_id == 0 {
        error["elements"] = json!(elements);
    } else if let Some(fields) = error.as_object_mut() {
        // A `placed` row must name its order, so this journal could not be complete.
        fields.remove("elements");
    }
    settled.error = Some(error);
    settled
}

/// Undoes `native::serialize_error`'s renames: an element holds the engine's own error.
fn element_error(error: &Value) -> Value {
    let mut error = if error.is_object() {
        error.clone()
    } else {
        json!({"message": message_of(error)})
    };
    let fields = error.as_object_mut().expect("an error object");
    fields.remove("name");
    let total = fields.remove("totalOrderCount");
    let failed_index = fields.remove("failedOrderIndex");
    if let Some(ids) = fields.remove("partialOrderIds") {
        let mut partial = json!({"orderIds": ids});
        if let Some(total) = total {
            partial["total"] = total;
        }
        if let Some(index) = failed_index {
            partial["failedIndex"] = index;
        }
        fields.insert("partial".into(), partial);
    }
    error
}

impl Settled {
    /// Nothing about any request can have reached the exchange.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn nothing_sent(&self) -> bool {
        self.error
            .as_ref()
            .is_some_and(|error| error["outcome"] == "notSent")
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Verb {
    Place,
    Close,
    Bump,
}

/// The requests of one sequential command, each named for the user.
pub(crate) struct Legs {
    verb: Verb,
    names: Vec<String>,
    amended: Vec<Value>,
    results: Vec<Result<Value, Value>>,
    /// One failure does not stop the requests after it.
    pub attempt_all: bool,
}

impl Legs {
    pub fn new(verb: Verb, names: Vec<String>, attempt_all: bool) -> Self {
        Self {
            verb,
            names,
            amended: Vec::new(),
            results: Vec::new(),
            attempt_all,
        }
    }

    pub fn bumps(orders: &[Value]) -> Self {
        let ids: Vec<Value> = orders.iter().map(|order| order["id"].clone()).collect();
        let names = ids
            .iter()
            .map(|id| id.as_str().unwrap_or("unknown order").to_string())
            .collect();
        Self {
            amended: ids,
            ..Self::new(Verb::Bump, names, true)
        }
    }

    pub fn record(&mut self, result: Result<Value, Value>) {
        self.results.push(result);
    }

    /// The whole command, with a request never attempted counted as not sent.
    pub fn settle(mut self, name_ids: bool) -> (Settled, String) {
        while self.results.len() < self.names.len() {
            self.record(Err(json!({"message":"not attempted","outcome":"notSent"})));
        }
        let message = self.message(name_ids);
        (settle(self.results, &self.amended), message)
    }

    fn message(&self, name_ids: bool) -> String {
        let (done, not_done) = match self.verb {
            Verb::Place => ("Placed", "Not placed"),
            Verb::Close => ("Closing", "Not closed"),
            Verb::Bump => ("Bumped", "Not bumped"),
        };
        let (mut accepted, mut refused, mut unconfirmed) = (Vec::new(), Vec::new(), Vec::new());
        for (name, result) in self.names.iter().zip(&self.results) {
            let ids = match result {
                Ok(_) if !self.amended.is_empty() => &Value::Null,
                Ok(ids) => ids,
                Err(error) => &error["partialOrderIds"],
            };
            let ids: Vec<_> = ids
                .as_array()
                .into_iter()
                .flatten()
                .filter(|_| name_ids)
                .filter_map(Value::as_str)
                .collect();
            let mut notes = Vec::new();
            if !ids.is_empty() {
                notes.push(format!("order IDs {}", ids.join(", ")));
            }
            let group = match result {
                Ok(_) => &mut accepted,
                Err(error) => {
                    notes.push(message_of(error).trim_end_matches('.').to_string());
                    if call_outcome(error) == "unknown" {
                        &mut unconfirmed
                    } else {
                        &mut refused
                    }
                }
            };
            group.push(if notes.is_empty() {
                name.clone()
            } else {
                format!("{name} ({})", notes.join("; "))
            });
        }
        let mut parts: Vec<_> = [
            (done, &accepted),
            (not_done, &refused),
            ("Not confirmed", &unconfirmed),
        ]
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(label, names)| format!("{label}: {}.", names.join(", ")))
        .collect();
        if !unconfirmed.is_empty() {
            parts.push(UNCONFIRMED_ORDER.into());
        }
        parts.join(" ")
    }
}
