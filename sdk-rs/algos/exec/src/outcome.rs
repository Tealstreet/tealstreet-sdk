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

/// Definite only when none of these calls can still take effect.
pub(crate) fn combined_outcome(errors: &[&Value]) -> &'static str {
    OUTCOMES[errors
        .iter()
        .map(|e| rank(call_outcome(e)))
        .max()
        .unwrap_or(0)]
}

/// `outcome`, or the least it can be once an earlier part went through.
#[inline(never)]
pub(crate) fn at_least(error: &mut Value, earlier: usize) {
    if let Some(outcome) = error.get_mut("outcome")
        && outcome.as_str().is_some_and(|own| rank(own) < earlier)
    {
        *outcome = OUTCOMES[earlier].into();
    }
}

/// What one finished step adds to a chain's rank; a step that sent nothing adds none.
pub(crate) fn step_rank(result: &Value) -> usize {
    let error = &result["errorDetails"];
    let went_out = result["success"] == true;
    if went_out && error.is_null() {
        return REJECTED;
    }
    let Some(outcome) = error["outcome"].as_str() else {
        return UNKNOWN;
    };
    let effects = went_out || call_outcome(error) != outcome;
    rank(outcome).max(usize::from(effects))
}

fn rank(outcome: &str) -> usize {
    OUTCOMES
        .iter()
        .position(|o| *o == outcome)
        .unwrap_or(UNKNOWN)
}

/// A refusal before any request, so a caller may send the command again.
pub(crate) fn refusal(message: &str) -> Value {
    let mut details = Map::new();
    put(&mut details, "message", message.into());
    put(&mut details, "outcome", "notSent".into());
    let mut result = Map::new();
    put(&mut result, "handled", true.into());
    put(&mut result, "success", false.into());
    put(&mut result, "error", message.into());
    put(&mut result, "errorDetails", Value::Object(details));
    Value::Object(result)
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
                let rank = rank(outcome);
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
pub(crate) const REJECTED: usize = 1;
pub(crate) const UNKNOWN: usize = 2;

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
        let mut groups = [
            (done, String::new()),
            (not_done, String::new()),
            ("Not confirmed", String::new()),
        ];
        for (name, result) in self.names.iter().zip(&self.results) {
            let (group, ids, error) = match result {
                Ok(_) if !self.amended.is_empty() => (0, &Value::Null, None),
                Ok(ids) => (0, ids, None),
                Err(error) => (
                    if call_outcome(error) == "unknown" {
                        2
                    } else {
                        1
                    },
                    &error["partialOrderIds"],
                    Some(message_of(error).trim_end_matches('.')),
                ),
            };
            let text = &mut groups[group].1;
            append(text, ", ", name);
            let mut notes = String::new();
            if let Some(ids) = ids.as_array().filter(|_| name_ids) {
                for id in ids.iter().filter_map(Value::as_str) {
                    append(&mut notes, ", ", id);
                }
            }
            if !notes.is_empty() {
                notes.insert_str(0, "order IDs ");
            }
            if let Some(error) = error {
                append(&mut notes, "; ", error);
            }
            if !notes.is_empty() {
                text.push_str(" (");
                text.push_str(&notes);
                text.push(')');
            }
        }
        let mut message = String::new();
        for (label, names) in &groups {
            if !names.is_empty() {
                append(&mut message, " ", label);
                message.push_str(": ");
                message.push_str(names);
                message.push('.');
            }
        }
        if !groups[2].1.is_empty() {
            append(&mut message, " ", UNCONFIRMED_ORDER);
        }
        message
    }
}

#[inline(never)]
fn append(text: &mut String, separator: &str, part: &str) {
    if !text.is_empty() {
        text.push_str(separator);
    }
    text.push_str(part);
}
