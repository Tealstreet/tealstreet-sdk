//! What a command of several requests can say about all of them.
use crate::message_of;
use safe_cex_engine::bracket_link::UNCONFIRMED_ORDER;
use serde_json::{Map, Value, json};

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
    // Reads as the least certain failure, never as whichever request came first.
    let mut worst: Option<(usize, usize, Value)> = None;
    let mut elements = Vec::with_capacity(total);
    let mut without_id = 0;
    for (index, result) in results.into_iter().enumerate() {
        let mut row = Map::new();
        put(&mut row, "index", index.into());
        let (status, key, value) = match result {
            Ok(_) if index < amended.len() => {
                settled.placed += 1;
                if amended[index].is_string() {
                    put(&mut row, "targetOrderId", amended[index].clone());
                }
                ("applied", "effect", "amend".into())
            }
            Ok(value) => {
                settled.placed += 1;
                let ids = value.as_array().map_or(&[][..], Vec::as_slice);
                without_id += usize::from(ids.is_empty());
                add_ids(&mut settled.ids, ids, false);
                ("placed", "orderIds", value)
            }
            Err(error) => {
                let outcome = call_outcome(&error);
                let rank = OUTCOMES.iter().position(|o| *o == outcome).unwrap_or(0);
                let status = if rank == UNKNOWN {
                    settled.unconfirmed += 1;
                    "unknown"
                } else {
                    settled.refused += 1;
                    "notSent"
                };
                if let Some(ids) = error["partialOrderIds"].as_array() {
                    add_ids(&mut settled.named, ids, true);
                }
                let element = element_error(&error);
                if worst.as_ref().is_none_or(|(worst, ..)| rank > *worst) {
                    worst = Some((rank, index, error));
                }
                (status, "error", element)
            }
        };
        put(&mut row, "status", status.into());
        put(&mut row, key, value);
        elements.push(Value::Object(row));
    }
    let Some((rank, index, error)) = worst else {
        return settled;
    };
    // An accepted request was sent, so the command as a whole never reads `notSent`.
    let rank = rank.max(usize::from(settled.placed > 0));
    let mut known = settled.ids.clone();
    add_ids(&mut known, &settled.named, true);
    let mut fields = fields_of(error);
    put(&mut fields, "outcome", OUTCOMES[rank].into());
    put(&mut fields, "totalOrderCount", total.into());
    put(&mut fields, "failedOrderIndex", index.into());
    put(
        &mut fields,
        "partialOrderCount",
        (known.len() + without_id).into(),
    );
    put(&mut fields, "partialOrderIds", Value::Array(known));
    if without_id == 0 {
        put(&mut fields, "elements", Value::Array(elements));
    } else {
        // A `placed` row must name its order, so this journal could not be complete.
        fields.remove("elements");
    }
    settled.error = Some(Value::Object(fields));
    settled
}

/// Least to most uncertain.
const OUTCOMES: [&str; 3] = ["notSent", "rejected", "unknown"];
const UNKNOWN: usize = 2;

// Kept out of line: inlined map writes made this several kilobytes in every venue's wasm.
#[inline(never)]
fn put(fields: &mut Map<String, Value>, key: &str, value: Value) {
    fields.insert(key.into(), value);
}

#[inline(never)]
fn add_ids(to: &mut Vec<Value>, ids: &[Value], once: bool) {
    for id in ids {
        if !once || !to.contains(id) {
            to.push(id.clone());
        }
    }
}

#[inline(never)]
fn fields_of(error: Value) -> Map<String, Value> {
    match error {
        Value::Object(fields) => fields,
        other => {
            let mut fields = Map::new();
            put(&mut fields, "message", message_of(&other).into());
            fields
        }
    }
}

/// Undoes `native::serialize_error`'s renames: an element holds the engine's own error.
#[inline(never)]
fn element_error(error: &Value) -> Value {
    let mut partial = Map::new();
    let mut fields = Map::new();
    for (key, value) in fields_of(error.clone()) {
        match key.as_str() {
            "name" => {}
            "partialOrderIds" => put(&mut partial, "orderIds", value),
            "totalOrderCount" => put(&mut partial, "total", value),
            "failedOrderIndex" => put(&mut partial, "failedIndex", value),
            _ => put(&mut fields, &key, value),
        }
    }
    if partial.contains_key("orderIds") {
        put(&mut fields, "partial", Value::Object(partial));
    }
    Value::Object(fields)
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
