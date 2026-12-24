//! Concurrent one-shot market slices; account credits are checked before release.
use crate::placement::{Placement, n, prepare_order};
use crate::{Host, call_outcome, message_of, resolve, rows};
use safe_cex_engine::error::UNCONFIRMED_ORDER;
use serde_json::{Map, Value, json};
pub(crate) fn prepare(
    symbol: &str,
    args: &[String],
    store: &Value,
    host: &mut impl Host,
) -> Result<(Vec<Value>, String, String), String> {
    let side = args
        .get(1)
        .filter(|s| matches!(s.as_str(), "buy" | "sell"))
        .ok_or("swarm: first argument must be 'buy' or 'sell'")?;
    let side = if side == "buy" { "buy" } else { "sell" };
    let mut index = 2;
    let mut target = symbol.to_string();
    if let Some(token) = args.get(index)
        && let Some(s) = resolve(store, token)
    {
        target = s;
        index += 1;
    }
    let size = args.get(index).ok_or("swarm: missing size")?;
    index += 1;
    if args.get(index).map(String::as_str) != Some("into") {
        return Err("swarm: expected 'into <count>' after size".into());
    }
    let count = args
        .get(index + 1)
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= crate::MAX_PARALLEL)
        .ok_or("swarm: native slice count must be from 1 to 32")?;
    index += 2;
    let mut reduce = false;
    let mut irregular = false;
    for token in args.iter().skip(index) {
        match token.as_str() {
            "reduce" => reduce = true,
            "irregular" => irregular = true,
            _ => {
                target = resolve(store, token)
                    .ok_or_else(|| format!("swarm: unexpected token \"{token}\""))?;
            }
        }
    }
    if !reduce
        && store["socketHealth"]["privateInitialized"] == true
        && store["socketHealth"]["privateHealthy"] == false
    {
        return Err("Account connection is degraded (private data stream is stale) — refusing to open or increase exposure. Wait for reconnect (run `health`); close / cancel / reduce-only orders stay allowed.".into());
    }
    let market = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == target)
        .ok_or_else(|| format!("Market not found for {target}"))?;
    #[cfg(feature = "options")]
    if market["isOption"] == true {
        return Err(safe_cex_algos::option_refusal("Swarm", &target));
    }
    let last = rows(store, "tickers")
        .iter()
        .find(|t| t["symbol"] == target)
        .map(|t| n(t, "last"))
        .unwrap_or(0.);
    let lot = market["precision"]["amount"]
        .as_f64()
        .filter(|n| *n != 0.)
        .unwrap_or(1e-8);
    let sized = if reduce && size.ends_with('%') {
        format!("{size}pos")
    } else {
        size.clone()
    };
    let total = Placement::sized(&target, side, &sized, false).size(store, market, last, lot)?;
    if total <= 0. || !total.is_finite() {
        return Err("swarm: total size resolved to zero contracts".into());
    }
    let mut weights = Vec::with_capacity(count);
    for _ in 0..count {
        weights.push(if irregular {
            let r = host.random()?;
            if !(0.0..1.0).contains(&r) {
                return Err("Invalid random distribution".into());
            }
            0.5 + r
        } else {
            1.
        });
    }
    let sum = weights.iter().sum::<f64>();
    let mut slices: Vec<_> = weights
        .iter()
        .map(|w| crate::placement::adjust(w / sum * total, lot))
        .collect();
    let sum = slices.iter().sum::<f64>();
    let delta = crate::placement::adjust(total - sum, lot);
    let last = slices.len() - 1;
    slices[last] = crate::placement::adjust(slices[last] + delta, lot);
    if slices.iter().any(|n| *n <= 0.) {
        return Err(format!(
            "swarm: total size too small to split into {count} (precision {lot})"
        ));
    }
    let orders=slices.into_iter().map(|amount|prepare_order(json!({"symbol":target,"side":side,"type":"market","amount":amount,"reduceOnly":reduce,"timeInForce":"GoodTillCancel"}),store)).collect::<Result<Vec<_>,_>>()?;
    Ok((orders, target, side.into()))
}

/// Every slice's answer as one result, in the engine's own batch error format.
pub(crate) struct Settled {
    pub ids: Vec<Value>,
    pub placed: usize,
    pub refused: usize,
    pub unconfirmed: usize,
    /// Order IDs a failed slice still named.
    named: Vec<Value>,
    pub error: Option<Value>,
}

pub(crate) fn settle(results: Vec<Result<Value, Value>>) -> Settled {
    let total = results.len();
    let mut settled = Settled {
        ids: Vec::new(),
        placed: 0,
        refused: 0,
        unconfirmed: 0,
        named: Vec::new(),
        error: None,
    };
    // Reads as the least certain failure, never as whichever slice came first.
    let mut worst: Option<(usize, usize, Value)> = None;
    let mut elements = Vec::with_capacity(total);
    let mut without_id = 0;
    for (index, result) in results.into_iter().enumerate() {
        let (status, key, value) = match result {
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
        let mut row = Map::new();
        put(&mut row, "index", index.into());
        put(&mut row, "status", status.into());
        put(&mut row, key, value);
        elements.push(Value::Object(row));
    }
    let Some((rank, index, error)) = worst else {
        return settled;
    };
    // An accepted slice was sent, so the swarm as a whole never reads `notSent`.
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

#[inline(never)]
fn order_ids(ids: &[Value]) -> String {
    let ids: Vec<_> = ids.iter().filter_map(Value::as_str).collect();
    if ids.is_empty() {
        return String::new();
    }
    format!(" (order IDs {})", ids.join(", "))
}

impl Settled {
    /// Nothing about any slice can have reached the exchange.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn nothing_sent(&self) -> bool {
        self.error
            .as_ref()
            .is_some_and(|error| error["outcome"] == "notSent")
    }

    pub fn summary(&self, symbol: &str, side: &str) -> String {
        let Self {
            placed,
            refused,
            unconfirmed,
            ..
        } = self;
        if *unconfirmed == 0 {
            return match (placed, refused) {
                (_, 0) => format!("Swarm placed: {placed} {symbol} {side} order(s)"),
                (0, _) => "Swarm: all orders failed to place".into(),
                _ => format!("Swarm partial: {placed} placed, {refused} failed"),
            };
        }
        let head = if *placed > 0 {
            format!("Swarm partial: {placed} placed{}, ", order_ids(&self.ids))
        } else {
            "Swarm: ".into()
        };
        let refused = if *refused > 0 {
            format!("{refused} failed, ")
        } else {
            String::new()
        };
        let named = order_ids(&self.named);
        format!(
            "{head}{refused}{unconfirmed} {symbol} {side} order(s) not confirmed{named}. {UNCONFIRMED_ORDER}"
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn expired_message(&self) -> String {
        let reason = self.error.as_ref().map(message_of).unwrap_or_default();
        if self.nothing_sent() {
            return format!("The swarm orders were not sent. {reason}");
        }
        let mut message = format!("The exchange confirmed {} swarm order(s).", self.placed);
        if self.refused > 0 {
            message.push_str(&format!(" {} order(s) failed.", self.refused));
        }
        if self.unconfirmed > 0 {
            message.push_str(&format!(
                " {} order(s) were not confirmed. {UNCONFIRMED_ORDER}",
                self.unconfirmed
            ));
        } else if self.refused > 0 {
            message.push(' ');
            message.push_str(reason);
        }
        message
    }
}
