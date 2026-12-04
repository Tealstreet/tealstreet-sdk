//! Read-only snapshots for the existing Live Activity proof route.
use safe_cex_engine::{engine::Fill, model::Order};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct Activities {
    rows: HashMap<String, Value>,
    completions: HashMap<String, Value>,
    orders: HashMap<String, HashSet<String>>,
    executions: HashMap<(String, String, String), (f64, f64)>,
    fills: HashMap<(String, String), (f64, f64, Option<f64>)>,
}

impl Activities {
    pub fn note_fills(&mut self, fills: &[Fill]) {
        for fill in fills {
            if let Some(id) = &fill.id
                && fill.amount > 0.0
                && fill.amount.is_finite()
                && fill.price > 0.0
                && fill.price.is_finite()
            {
                self.executions.insert(
                    (fill.symbol.clone(), fill.order_id.clone(), id.clone()),
                    (fill.amount, fill.price),
                );
            }
        }
    }

    pub fn observe(&mut self, op: &str, data: &str) {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if op == "algo:activity" && value["algoType"] == "exec" {
            if let Some(id) = value["jobId"].as_str() {
                self.rows.insert(id.into(), value);
            }
            return;
        }
        if op == "twap:stateUpdate" {
            if let Some(rows) = value.as_object() {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|(id, raw)| {
                        let mut row = raw.get("state").cloned().unwrap_or_else(|| raw.clone());
                        if let Some(options) = raw.get("options").and_then(Value::as_object) {
                            for (key, value) in options {
                                if row.get(key).is_none() {
                                    row[key] = value.clone();
                                }
                            }
                        }
                        row["id"] = json!(id);
                        row
                    })
                    .collect();
                self.update(json!([]), json!(rows), &[]);
            }
            return;
        }
        if op == "algo:start" {
            self.update(json!([value]), json!([]), &[]);
            return;
        }
        let Some(id) = value["id"].as_str() else {
            return;
        };
        match op {
            "algo:orders" => {
                for order in value["orderIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    self.orders
                        .entry(id.into())
                        .or_default()
                        .insert(order.into());
                }
            }
            "chaser:complete" | "twap:complete" => {
                self.completions.insert(id.into(), value.clone());
                if let Some(row) = self.rows.get_mut(id) {
                    let reason = value["stopReason"]
                        .as_str()
                        .or_else(|| value["end"].as_str())
                        .unwrap_or("");
                    row["status"] = json!(match reason.split(';').next().unwrap_or("") {
                        "Completed"
                        | "Fully filled already"
                        | "Fully filled via fill events"
                        | "Fully filled via REST check"
                        | "Terminated by length condition"
                        | "completed"
                        | "finished" => "completed",
                        "User cancelled"
                        | "User cancelled, kept order in book"
                        | "Stopped by nuke"
                        | "stopped" => "stopped",
                        _ => "failed",
                    });
                    if let Some(fill) = value["filled"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        row["filled"] = json!(fill);
                        row["averagePrice"] = Value::Null;
                    }
                    row["endsAt"] = Value::Null;
                    row["updatedAt"] = json!(crate::accounts::now_ms());
                }
            }
            _ => {}
        }
    }

    pub fn update(&mut self, chasers: Value, twaps: Value, orders: &[Order]) -> Vec<Value> {
        let now = crate::accounts::now_ms();
        self.rows.retain(|_, row| {
            row["updatedAt"]
                .as_f64()
                .is_some_and(|at| (now as f64) - at < 8.0 * 3_600_000.0)
        });
        for (kind, rows) in [("twap", twaps), ("chaser", chasers)] {
            for raw in rows.as_array().into_iter().flatten() {
                let Some(id) = raw["id"].as_str() else {
                    continue;
                };
                let symbol = raw["symbol"]
                    .as_str()
                    .or_else(|| raw["activeMarket"]["symbol"].as_str())
                    .unwrap_or("");
                let Some(target) = raw["size"].as_f64().filter(|v| v.is_finite() && *v != 0.0)
                else {
                    continue;
                };
                let parent = raw["twapId"].as_str().unwrap_or(id);
                for order in raw["currentOrderIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    self.orders
                        .entry(parent.into())
                        .or_default()
                        .insert(order.into());
                }
                if parent != id {
                    continue;
                }
                if self.rows.get(id).is_some_and(terminal) {
                    continue;
                }
                let status = raw["status"].as_str().unwrap_or("running");
                let count = raw["ordersCount"].as_f64().unwrap_or(0.0);
                let left = raw["ordersSizes"].as_array().map_or(0, Vec::len) as f64;
                let interval = raw["duration"].as_f64().unwrap_or(0.0) * 60_000.0 / count;
                let end = raw["nextOrderAt"]
                    .as_f64()
                    .filter(|next| *next > 0.0)
                    .map(|next| next + (left - 1.0).max(0.0) * interval)
                    .filter(|v| v.is_finite());
                self.rows.insert(id.into(), json!({ "jobId": id, "algoType": kind, "symbol": symbol,
                    "side": raw["side"], "status": status, "target": target.abs(), "filled": raw["filled"],
                    "averagePrice": null, "endsAt": if status == "running" { end } else { None }, "updatedAt": now }));
            }
        }
        for (id, owned) in &self.orders {
            let Some(row) = self.rows.get(id) else {
                continue;
            };
            let symbol = row["symbol"].as_str().unwrap_or("");
            for order in orders
                .iter()
                .filter(|o| o.symbol == symbol && owned.contains(&o.id))
            {
                let filled = order
                    .extra
                    .as_ref()
                    .and_then(|e| e.filled_in_placement_units)
                    .unwrap_or(order.filled);
                if !filled.is_finite() || filled < 0.0 {
                    continue;
                }
                let executions: Vec<_> = self
                    .executions
                    .iter()
                    .filter(|((symbol, id, _), _)| symbol == &order.symbol && id == &order.id)
                    .map(|(_, fill)| fill)
                    .collect();
                let amount: f64 = executions.iter().map(|fill| fill.0).sum();
                let cost: f64 = executions.iter().map(|fill| fill.0 * fill.1).sum();
                let price = (amount > 0.0 && (amount - order.filled).abs() <= amount * 1e-8)
                    .then_some(cost / amount);
                let key = (id.clone(), order.id.clone());
                if self.fills.get(&key).is_none_or(|old| filled >= old.0) {
                    self.fills.insert(key, (filled, order.filled, price));
                }
            }
        }
        for (id, row) in &mut self.rows {
            if row["algoType"] == "exec" {
                continue;
            }
            row["averagePrice"] = Value::Null;
            let fills: Vec<_> = self
                .fills
                .iter()
                .filter(|((job, _), _)| job == id)
                .map(|(_, f)| f)
                .collect();
            if !fills.is_empty() {
                let filled: f64 = fills.iter().map(|f| f.0).sum();
                let base: f64 = fills.iter().map(|f| f.1).sum();
                if filled.is_finite() {
                    row["filled"] = json!(filled.max(row["filled"].as_f64().unwrap_or(0.0)));
                }
                if (filled - row["filled"].as_f64().unwrap_or(0.0)).abs() <= 1e-9
                    && base > 0.0
                    && fills.iter().all(|f| f.0 == 0.0 || f.2.is_some())
                {
                    let cost: f64 = fills.iter().map(|f| f.1 * f.2.unwrap_or(0.0)).sum();
                    row["averagePrice"] = json!(cost / base);
                }
            }
        }
        let completions: Vec<_> = self
            .completions
            .iter()
            .filter(|(id, _)| self.rows.contains_key(*id))
            .map(|(id, value)| (id.clone(), value.clone()))
            .collect();
        for (id, value) in completions {
            self.completions.remove(&id);
            let op = if value.get("stopReason").is_some() {
                "chaser:complete"
            } else {
                "twap:complete"
            };
            self.observe(op, &value.to_string());
            self.completions.remove(&id);
        }
        if self.rows.len() > 512 {
            let mut by_time: Vec<_> = self
                .rows
                .iter()
                .map(|(id, row)| (id.clone(), row["updatedAt"].as_f64().unwrap_or(0.0)))
                .collect();
            by_time.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (id, _) in by_time.into_iter().take(self.rows.len() - 512) {
                self.rows.remove(&id);
            }
        }
        if self.executions.len() > 8192 {
            self.executions.clear();
        }
        if self.completions.len() > 512 {
            self.completions.clear();
        }
        self.orders.retain(|id, _| self.rows.contains_key(id));
        self.fills.retain(|(id, _), _| self.rows.contains_key(id));
        self.rows.values().cloned().collect()
    }

    pub fn active_execs(&self) -> Vec<Value> {
        self.rows
            .values()
            .filter(|row| row["algoType"] == "exec" && !terminal(row))
            .cloned()
            .collect()
    }

    pub fn read(&self, id: &str, symbol: &str, kind: &str) -> Value {
        self.rows
            .get(id)
            .filter(|row| row["symbol"] == symbol && row["algoType"] == kind)
            .map(|row| json!({ "status": "algo", "algo": row }))
            .unwrap_or_else(|| json!({ "status": "unavailable" }))
    }
}
fn terminal(row: &Value) -> bool {
    matches!(
        row["status"].as_str(),
        Some("completed" | "stopped" | "failed")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_chase_progress_and_terminal_state_are_retained() {
        let mut activities = Activities::default();
        let rows = json!([{"id":"c", "symbol":"BTCUSDT", "side":"buy", "size":2, "filled":1}]);
        activities.update(rows.clone(), json!([]), &[]);
        assert_eq!(
            activities.read("c", "BTCUSDT", "chaser")["algo"]["filled"].as_f64(),
            Some(1.0)
        );
        assert_eq!(
            activities.read("c", "ETHUSDT", "chaser")["status"],
            "unavailable"
        );
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"Completed","filled":2}"#,
        );
        activities.update(rows, json!([]), &[]);
        assert_eq!(
            activities.read("c", "BTCUSDT", "chaser")["algo"]["status"],
            "completed"
        );
        assert_eq!(
            activities.read("c", "BTCUSDT", "chaser")["algo"]["filled"].as_f64(),
            Some(2.0)
        );
    }
    #[test]
    fn missing_rows_do_not_claim_success_and_submitted_slices_do_not_count_as_fills() {
        let mut activities = Activities::default();
        activities.update(
            json!([]),
            json!([{"id":"t", "activeMarket":{"symbol":"BTCUSDT"},
            "side":"sell", "size":-2, "ordersExecuted":2,"ordersCount":4,"status":"running"}]),
            &[],
        );
        activities.update(json!([]), json!([]), &[]);
        let row = activities.read("t", "BTCUSDT", "twap");
        assert_eq!(row["algo"]["status"], "running");
        assert_eq!(row["algo"]["filled"], Value::Null);
        assert_eq!(row["algo"]["target"], 2.0);
    }
}

#[cfg(test)]
mod race_tests {
    use super::*;
    #[test]
    fn completion_before_snapshot_keeps_its_measured_total() {
        let mut activities = Activities::default();
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"Fully filled via fill events","filled":2}"#,
        );
        activities.update(
            json!([{"id":"c","symbol":"BTCUSDT","side":"buy","size":2,"filled":0}]),
            json!([]),
            &[],
        );
        assert_eq!(
            activities.read("c", "BTCUSDT", "chaser")["algo"]["status"],
            "completed"
        );
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(
            activities.read("c", "BTCUSDT", "chaser")["algo"]["filled"].as_f64(),
            Some(2.0)
        );
    }
}

#[cfg(test)]
mod exec_tests {
    use super::*;
    #[test]
    fn exec_steps_survive_snapshots_and_rejoin_without_order_fills() {
        let mut activities = Activities::default();
        let mut row = json!({"jobId":"exec", "algoType":"exec", "symbol":"EXEC", "status":"running", "target":2, "filled":0, "completedSteps":0, "totalSteps":2, "currentStepSymbol":"BTCUSDT", "currentStepSide":"buy", "updatedAt":crate::accounts::now_ms()});
        activities.observe("algo:activity", &row.to_string());
        assert_eq!(activities.active_execs().len(), 1);
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(
            activities.read("exec", "EXEC", "exec")["algo"]["completedSteps"],
            0
        );
        row["completedSteps"] = json!(2);
        row["filled"] = json!(2);
        row["status"] = json!("completed");
        activities.observe("algo:activity", &row.to_string());
        assert!(activities.active_execs().is_empty());
        assert_eq!(
            activities.read("exec", "EXEC", "exec")["algo"]["status"],
            "completed"
        );
    }
}
