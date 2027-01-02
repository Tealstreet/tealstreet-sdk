//! Read-only snapshots for the existing Live Activity proof route.
use safe_cex_engine::{
    engine::Fill,
    model::{Order, OrderStatus},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

/// Owned order ids one job may await before its measured fills are incomplete.
const AWAITED_ORDERS: usize = 64;
/// Measured orders one job may hold at once before its measured fills are incomplete.
const HELD_ORDERS: usize = 1024;
/// Retired order ids one job remembers, so a re-listed one is never counted twice.
const RETIRED_ORDERS: usize = 256;
/// Ended, filled orders one job keeps until their executions arrive to price them.
const PRICING_ORDERS: usize = 64;
/// Executions the account keeps; past it unmatched ones go first, then tracked ones.
const EXECUTIONS: usize = 8192;

#[derive(Clone, Copy)]
struct Measured {
    filled: f64,
    base: f64,
    price: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    count: usize,
    filled: f64,
    base: f64,
    cost: f64,
    unpriced: bool,
}

impl Totals {
    fn add(&mut self, fill: &Measured) {
        self.count += 1;
        self.filled += fill.filled;
        self.base += fill.base;
        self.cost += fill.base * fill.price.unwrap_or(0.0);
        self.unpriced |= fill.filled != 0.0 && fill.price.is_none();
    }
}

/// One job's order journal: held orders are measured live; ended ones fold into `settled`.
#[derive(Default)]
struct JobOrders {
    awaited: VecDeque<String>,
    held: HashMap<String, Measured>,
    /// Ended with fills the engine reported before the executions that price them.
    pricing: VecDeque<(String, Measured)>,
    retired: VecDeque<String>,
    settled: Totals,
    /// An owned order went unmeasured: its fills are a lower bound with no average.
    incomplete: bool,
}

impl JobOrders {
    fn own(&mut self, id: &str) {
        if self.tracks(id) || self.retired.iter().any(|known| known == id) {
            return;
        }
        if self.awaited.len() == AWAITED_ORDERS {
            self.awaited.pop_front();
            self.incomplete = true;
        }
        self.awaited.push_back(id.into());
    }

    fn measure(&mut self, id: &str, fill: Measured) {
        if let Some(old) = self.held.get_mut(id) {
            if fill.filled >= old.filled {
                *old = fill;
            }
            return;
        }
        let Some(index) = self.awaited.iter().position(|known| known == id) else {
            return;
        };
        self.awaited.remove(index);
        if self.held.len() == HELD_ORDERS {
            self.incomplete = true;
        } else {
            self.held.insert(id.into(), fill);
        }
    }

    /// Orders whose executions may still change this job's totals.
    fn tracks(&self, id: &str) -> bool {
        self.held.contains_key(id)
            || self.awaited.iter().any(|known| known == id)
            || self.pricing.iter().any(|(known, _)| known == id)
    }

    fn tracked(&self) -> impl Iterator<Item = &str> {
        self.held
            .keys()
            .chain(&self.awaited)
            .chain(self.pricing.iter().map(|(id, _)| id))
            .map(String::as_str)
    }

    /// Ends a held order; returns the ids folded into `settled`, whose executions are spent.
    fn retire(&mut self, id: &str) -> Vec<String> {
        let Some(fill) = self.held.remove(id) else {
            return Vec::new();
        };
        if fill.filled == 0.0 || fill.price.is_some() {
            self.settle(id.into(), &fill);
            return vec![id.into()];
        }
        let mut spent = Vec::new();
        if self.pricing.len() == PRICING_ORDERS
            && let Some((old, unpriced)) = self.pricing.pop_front()
        {
            // Its quantity still counts; `Totals::add` withholds the job's average.
            self.settle(old.clone(), &unpriced);
            spent.push(old);
        }
        self.pricing.push_back((id.into(), fill));
        spent
    }

    fn settle(&mut self, id: String, fill: &Measured) {
        self.settled.add(fill);
        if self.retired.len() == RETIRED_ORDERS {
            self.retired.pop_front();
        }
        self.retired.push_back(id);
    }

    fn totals(&self) -> Totals {
        let mut totals = self.settled;
        for fill in self
            .held
            .values()
            .chain(self.pricing.iter().map(|(_, f)| f))
        {
            totals.add(fill);
        }
        totals
    }
}

#[derive(Default)]
pub(crate) struct Activities {
    /// The algo host stopped: only a completion event may change a row's outcome now.
    stopped: bool,
    incomplete_membership: bool,
    rows: HashMap<String, Value>,
    completions: HashMap<String, (&'static str, Value)>,
    /// Jobs a typed unknown order outcome halted; a later snapshot never revives them.
    halted: HashSet<String>,
    orders: HashMap<String, JobOrders>,
    executions: HashMap<(String, String, String), (f64, f64)>,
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
        if self.executions.len() <= EXECUTIONS {
            return;
        }
        let Self {
            orders, executions, ..
        } = self;
        let tracked: HashSet<&str> = orders.values().flat_map(JobOrders::tracked).collect();
        executions.retain(|(_, order, _), _| tracked.contains(order.as_str()));
        // Halving keeps this scan amortised; past it no tracked average is provable.
        if executions.len() > EXECUTIONS / 2 {
            let evidenced: HashSet<&str> = executions.keys().map(|(_, o, _)| o.as_str()).collect();
            for job in orders.values_mut() {
                let dropped = job.tracked().any(|order| evidenced.contains(order));
                job.incomplete |= dropped;
            }
            executions.clear();
        }
    }

    pub fn observe(&mut self, op: &str, data: &str) {
        self.record(op, data);
        self.hold_stopped();
    }

    fn record(&mut self, op: &str, data: &str) {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if op == "algo:activity" && value["algoType"] == "exec" {
            if let Some(id) = value["jobId"].as_str() {
                if self
                    .rows
                    .get(id)
                    .is_some_and(|old| settled(old) || ended(old) && !ended(&value))
                {
                    return;
                }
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
                self.merge(json!([]), json!(rows), crate::accounts::now_ms());
                self.refresh();
            }
            return;
        }
        if op == "algo:start" {
            self.merge(json!([value]), json!([]), crate::accounts::now_ms());
            self.refresh();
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
                    self.orders.entry(id.into()).or_default().own(order);
                }
            }
            "twap:outcome" => {
                self.halted.insert(id.into());
                match self.rows.get_mut(id) {
                    Some(row) if !settled(row) => {
                        end_unknown(row, crate::accounts::now_ms());
                    }
                    Some(_) => {}
                    None => {
                        self.completions
                            .entry(id.into())
                            .or_insert(("twap:outcome", value));
                    }
                }
            }
            "chaser:complete" | "twap:complete" => {
                let op = if op == "chaser:complete" {
                    "chaser:complete"
                } else {
                    "twap:complete"
                };
                self.completions.insert(id.into(), (op, value.clone()));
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
                        // The same quantity keeps its price; a new one waits for the journal's.
                        if row["filled"]
                            .as_f64()
                            .is_none_or(|old| (old - fill).abs() > 1e-9)
                        {
                            row["averagePrice"] = Value::Null;
                        }
                        row["filled"] = json!(fill);
                    }
                    row["endsAt"] = Value::Null;
                    row["updatedAt"] = json!(crate::accounts::now_ms());
                }
            }
            _ => {}
        }
    }

    /// The account's complete chaser and TWAP lists: a running job missing from both ended
    /// without a completion, and orders neither listed nor open are folded into their totals.
    pub fn update(&mut self, chasers: Value, twaps: Value, orders: &[Order]) -> Vec<Value> {
        let now = crate::accounts::now_ms();
        self.rows.retain(|_, row| {
            !ended(row)
                || row["updatedAt"]
                    .as_f64()
                    .is_some_and(|at| (now as f64) - at < 8.0 * 3_600_000.0)
        });
        let listed = self.merge(chasers, twaps, now);
        for (id, row) in &mut self.rows {
            if row["algoType"] != "exec" && !ended(row) && !listed.contains_key(id) {
                end_unknown(row, now);
            }
        }
        self.measure(orders, &listed);
        self.refresh();
        self.hold_stopped();
        self.rows.values().cloned().collect()
    }

    /// The algo host stopped: no row it kept, or a later progress report, may be served as live.
    pub fn invalidate(&mut self) {
        self.stopped = true;
        self.hold_stopped();
    }

    fn hold_stopped(&mut self) {
        if !self.stopped {
            return;
        }
        let now = crate::accounts::now_ms();
        for row in self.rows.values_mut() {
            if !ended(row) {
                end_unknown(row, now);
            }
        }
    }

    /// Snapshot rows, keyed by job, with the order ids each job lists as current.
    fn merge(
        &mut self,
        chasers: Value,
        twaps: Value,
        now: u64,
    ) -> HashMap<String, HashSet<String>> {
        let mut listed = HashMap::<String, HashSet<String>>::new();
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
                let current = listed.entry(parent.into()).or_default();
                for order in raw["currentOrderIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    current.insert(order.into());
                    self.orders.entry(parent.into()).or_default().own(order);
                }
                if parent != id {
                    continue;
                }
                if self.rows.get(id).is_some_and(settled)
                    || self.halted.contains(id) && self.rows.contains_key(id)
                {
                    continue;
                }
                // Only a completion event says how a job ended; a snapshot claims no outcome.
                // A stopped chase may still be settling its cancel, so it is no longer running.
                let status = match raw["status"].as_str() {
                    _ if raw["isStopped"] == true => "unknown",
                    None => "running",
                    Some(status @ ("running" | "paused" | "idle")) => status,
                    Some(_) => "unknown",
                };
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
                if self.halted.contains(id) {
                    end_unknown(self.rows.get_mut(id).expect("inserted above"), now);
                }
            }
        }
        // A TWAP's child chases are listed under it, never as jobs of their own.
        listed.retain(|id, _| {
            self.rows
                .get(id)
                .is_some_and(|row| row["algoType"] != "exec")
        });
        listed
    }

    fn measure(&mut self, orders: &[Order], listed: &HashMap<String, HashSet<String>>) {
        let Self {
            rows,
            orders: jobs,
            executions,
            ..
        } = self;
        for (id, job) in jobs.iter_mut() {
            let Some(row) = rows.get(id) else {
                continue;
            };
            let symbol = row["symbol"].as_str().unwrap_or("");
            for order in orders.iter().filter(|o| o.symbol == symbol) {
                if !job.held.contains_key(&order.id) && !job.awaited.contains(&order.id) {
                    continue;
                }
                let filled = order
                    .extra
                    .as_ref()
                    .and_then(|e| e.filled_in_placement_units)
                    .unwrap_or(order.filled);
                if !filled.is_finite() || filled < 0.0 {
                    continue;
                }
                job.measure(
                    &order.id,
                    Measured {
                        filled,
                        base: order.filled,
                        price: price(executions, &order.symbol, &order.id, order.filled),
                    },
                );
            }
            let mut spent = Vec::new();
            job.pricing.retain(|(order, fill)| {
                let Some(price) = price(executions, symbol, order, fill.base) else {
                    return true;
                };
                spent.push((
                    order.clone(),
                    Measured {
                        price: Some(price),
                        ..*fill
                    },
                ));
                false
            });
            for (order, fill) in &spent {
                job.settle(order.clone(), fill);
            }
            let mut spent: Vec<_> = spent.into_iter().map(|(order, _)| order).collect();
            // An order ends once the venue closes it, or once it leaves both the book and its job.
            let current = listed.get(id);
            let ended: Vec<_> = job
                .held
                .keys()
                .filter(
                    |held| match orders.iter().find(|o| o.symbol == symbol && o.id == **held) {
                        Some(order) => {
                            matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                        }
                        None => current.is_none_or(|ids| !ids.contains(*held)),
                    },
                )
                .cloned()
                .collect();
            for order in ended {
                spent.extend(job.retire(&order));
            }
            for order in spent {
                executions.retain(|(row_symbol, row_order, _), _| {
                    row_symbol != symbol || row_order != &order
                });
            }
        }
    }

    fn refresh(&mut self) {
        for (id, row) in &mut self.rows {
            if row["algoType"] == "exec" {
                continue;
            }
            row["averagePrice"] = Value::Null;
            let Some(job) = self.orders.get(id) else {
                continue;
            };
            let totals = job.totals();
            if totals.count == 0 {
                continue;
            }
            if totals.filled.is_finite() {
                row["filled"] = json!(totals.filled.max(row["filled"].as_f64().unwrap_or(0.0)));
            }
            if !job.incomplete
                && (totals.filled - row["filled"].as_f64().unwrap_or(0.0)).abs() <= 1e-9
                && totals.base > 0.0
                && !totals.unpriced
            {
                row["averagePrice"] = json!(totals.cost / totals.base);
            }
        }
        let completions: Vec<_> = self
            .completions
            .iter()
            .filter(|(id, _)| self.rows.contains_key(*id))
            .map(|(id, value)| (id.clone(), value.clone()))
            .collect();
        for (id, (op, value)) in completions {
            self.completions.remove(&id);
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
                if let Some(row) = self.rows.remove(&id) {
                    self.incomplete_membership |= !ended(&row);
                }
            }
        }
        if self.completions.len() > 512 {
            self.completions.clear();
        }
        self.orders.retain(|id, _| self.rows.contains_key(id));
        self.halted
            .retain(|id| self.rows.contains_key(id) || self.completions.contains_key(id));
    }

    pub fn active_execs(&self) -> Vec<Value> {
        self.rows
            .values()
            .filter(|row| row["algoType"] == "exec" && !ended(row))
            .cloned()
            .collect()
    }

    pub(crate) fn active_rows(&self) -> Option<Vec<Value>> {
        if self.stopped || self.incomplete_membership {
            return None;
        }
        Some(
            self.rows
                .values()
                .filter(|row| !ended(row))
                .cloned()
                .collect(),
        )
    }

    /// The price of an order this job has live on `symbol`.
    pub(crate) fn resting_price(&self, id: &str, symbol: &str, orders: &[Order]) -> Option<f64> {
        let job = self.orders.get(id)?;
        orders
            .iter()
            .filter(|order| {
                order.symbol == symbol
                    && !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                    && (job.held.contains_key(&order.id) || job.awaited.contains(&order.id))
            })
            .map(|order| order.price)
            .find(|price| price.is_finite() && *price > 0.0)
    }

    pub fn read(&self, id: &str, symbol: &str, kind: &str) -> Value {
        self.rows
            .get(id)
            .filter(|row| row["symbol"] == symbol && row["algoType"] == kind)
            .map(|row| json!({ "status": "algo", "algo": row }))
            .unwrap_or_else(|| json!({ "status": "unavailable" }))
    }
}

/// The average of an order's executions, once they account for all of its fills.
fn price(
    executions: &HashMap<(String, String, String), (f64, f64)>,
    symbol: &str,
    order: &str,
    filled: f64,
) -> Option<f64> {
    let (amount, cost) = executions
        .iter()
        .filter(|((row_symbol, row_order, _), _)| row_symbol == symbol && row_order == order)
        .fold((0.0, 0.0), |(amount, cost), (_, fill)| {
            (amount + fill.0, cost + fill.0 * fill.1)
        });
    (amount > 0.0 && (amount - filled).abs() <= amount * 1e-8).then_some(cost / amount)
}

/// Outcomes only a completion event can report; no snapshot replaces them.
fn settled(row: &Value) -> bool {
    matches!(
        row["status"].as_str(),
        Some("completed" | "stopped" | "failed")
    )
}

fn ended(row: &Value) -> bool {
    settled(row) || row["status"] == "unknown"
}

fn end_unknown(row: &mut Value, now: u64) {
    row["status"] = json!("unknown");
    row["endsAt"] = Value::Null;
    row["updatedAt"] = json!(now);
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
        assert_eq!(row["algo"]["status"], "unknown");
        assert_eq!(row["algo"]["endsAt"], Value::Null);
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

#[cfg(test)]
mod journal_tests {
    use super::*;

    const TWAP: &str = r#"{"id":"t","activeMarket":{"symbol":"BTCUSDT"},"side":"buy","size":2,
        "status":"running","ordersCount":4,"duration":4,"nextOrderAt":1000,"ordersSizes":[1,1]}"#;

    fn twap(orders: &[&str]) -> Value {
        let mut row: Value = serde_json::from_str(TWAP).unwrap();
        row["currentOrderIds"] = json!(orders);
        json!([row])
    }

    fn chase(orders: &[&str]) -> Value {
        json!([{"id":"c","symbol":"BTCUSDT","side":"buy","size":1000,"filled":0,"currentOrderIds":orders}])
    }

    fn order(id: &str, status: &str, filled: f64) -> Order {
        serde_json::from_value(
            json!({"id":id,"status":status,"symbol":"BTCUSDT","type":"limit",
            "side":"buy","price":100.0,"amount":1.0,"filled":filled,"remaining":1.0 - filled,
            "reduceOnly":false,"lastUpdate":0.0}),
        )
        .unwrap()
    }

    fn fill(order: &str, id: &str, amount: f64, price: f64) -> Fill {
        Fill {
            id: Some(id.into()),
            order_id: order.into(),
            symbol: "BTCUSDT".into(),
            side: safe_cex_engine::model::OrderSide::Buy,
            price,
            amount,
        }
    }

    fn algo(activities: &Activities, id: &str, kind: &str) -> Value {
        activities.read(id, "BTCUSDT", kind)["algo"].clone()
    }

    #[test]
    fn a_twap_halted_on_an_unknown_outcome_is_terminal_and_stays_so() {
        let mut activities = Activities::default();
        activities.update(json!([]), twap(&[]), &[]);
        assert_eq!(algo(&activities, "t", "twap")["status"], "running");
        assert!(algo(&activities, "t", "twap")["endsAt"].is_number());
        activities.observe(
            "twap:outcome",
            r#"{"id":"t","error":{"message":"pending child","outcome":"unknown"}}"#,
        );
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["status"], "unknown");
        assert_eq!(row["endsAt"], Value::Null);
        // Neither its final state row nor a stale listing makes it live or completed.
        activities.observe(
            "twap:stateUpdate",
            r#"{"t":{"options":{"side":"buy","activeMarket":{"symbol":"BTCUSDT"}},
                "state":{"status":"completed","size":2}}}"#,
        );
        activities.update(json!([]), twap(&[]), &[]);
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(algo(&activities, "t", "twap")["status"], "unknown");
    }

    #[test]
    fn an_unknown_outcome_before_the_first_snapshot_still_ends_the_row() {
        let mut activities = Activities::default();
        activities.observe("twap:outcome", r#"{"id":"t","error":{}}"#);
        activities.update(json!([]), twap(&[]), &[]);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["status"], "unknown");
        assert_eq!(row["endsAt"], Value::Null);
    }

    #[test]
    fn only_a_completion_event_reports_how_a_job_ended() {
        let mut activities = Activities::default();
        activities.observe(
            "twap:stateUpdate",
            r#"{"t":{"options":{"side":"buy","activeMarket":{"symbol":"BTCUSDT"}},
                "state":{"status":"completed","size":2}}}"#,
        );
        assert_eq!(algo(&activities, "t", "twap")["status"], "unknown");
        activities.observe("twap:complete", r#"{"id":"t","end":"finished"}"#);
        assert_eq!(algo(&activities, "t", "twap")["status"], "completed");
        // A completion outranks a later unknown outcome and later listings.
        activities.observe("twap:outcome", r#"{"id":"t","error":{}}"#);
        activities.update(json!([]), twap(&[]), &[]);
        assert_eq!(algo(&activities, "t", "twap")["status"], "completed");
    }

    #[test]
    fn an_unlisted_job_ends_unknown_until_a_restore_lists_it_again() {
        let mut activities = Activities::default();
        activities.update(chase(&[]), twap(&[]), &[]);
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(algo(&activities, "t", "twap")["status"], "unknown");
        assert_eq!(algo(&activities, "c", "chaser")["status"], "unknown");
        assert_eq!(algo(&activities, "t", "twap")["endsAt"], Value::Null);
        activities.update(chase(&[]), twap(&[]), &[]);
        assert_eq!(algo(&activities, "t", "twap")["status"], "running");
        assert_eq!(algo(&activities, "c", "chaser")["status"], "running");
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"User cancelled","filled":0}"#,
        );
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(algo(&activities, "c", "chaser")["status"], "stopped");
    }

    #[test]
    fn a_stopped_host_invalidates_live_rows_and_late_completions_still_refine_them() {
        let mut activities = Activities::default();
        activities.update(chase(&[]), twap(&[]), &[]);
        let exec = json!({"jobId":"e","algoType":"exec","symbol":"BTCUSDT","status":"running",
            "updatedAt":crate::accounts::now_ms()});
        activities.observe("algo:activity", &exec.to_string());
        activities.observe("chaser:complete", r#"{"id":"c","stopReason":"Completed"}"#);
        activities.invalidate();
        assert_eq!(algo(&activities, "t", "twap")["status"], "unknown");
        assert_eq!(algo(&activities, "t", "twap")["endsAt"], Value::Null);
        assert_eq!(algo(&activities, "e", "exec")["status"], "unknown");
        assert_eq!(algo(&activities, "c", "chaser")["status"], "completed");
        assert!(activities.active_execs().is_empty());
        activities.observe("twap:complete", r#"{"id":"t","end":"stopped"}"#);
        assert_eq!(algo(&activities, "t", "twap")["status"], "stopped");
    }

    #[test]
    fn a_long_replacement_chase_keeps_only_held_orders_and_its_cumulative_progress() {
        let mut activities = Activities::default();
        let rounds = 5_000;
        for round in 0..rounds {
            let id = format!("o{round}");
            activities.update(chase(&[&id]), json!([]), &[order(&id, "open", 0.0)]);
            activities.note_fills(&[fill(&id, &format!("f{round}"), 0.1, 100.0 + round as f64)]);
            activities.update(chase(&[&id]), json!([]), &[order(&id, "open", 0.1)]);
            // Replaced: cancelled with its partial fill, or gone from the book.
            let ended = if round % 2 == 0 {
                vec![order(&id, "canceled", 0.1)]
            } else {
                Vec::new()
            };
            activities.update(chase(&[]), json!([]), &ended);
        }
        let job = &activities.orders["c"];
        assert!(job.held.is_empty() && job.awaited.is_empty());
        assert_eq!(job.retired.len(), RETIRED_ORDERS);
        assert!(!job.incomplete);
        assert!(activities.executions.is_empty());
        let row = algo(&activities, "c", "chaser");
        assert!((row["filled"].as_f64().unwrap() - rounds as f64 * 0.1).abs() < 1e-6);
        let mean = 100.0 + (rounds - 1) as f64 / 2.0;
        assert!((row["averagePrice"].as_f64().unwrap() - mean).abs() < 1e-6);
    }

    #[test]
    fn a_retired_order_listed_again_is_not_counted_twice() {
        let mut activities = Activities::default();
        activities.note_fills(&[fill("a", "f", 1.0, 100.0)]);
        activities.update(json!([]), twap(&["a"]), &[order("a", "closed", 1.0)]);
        activities.update(json!([]), twap(&["a"]), &[order("a", "closed", 1.0)]);
        activities.observe("algo:orders", r#"{"id":"t","orderIds":["a"]}"#);
        activities.update(json!([]), twap(&["a"]), &[order("a", "closed", 1.0)]);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some(1.0));
        assert_eq!(row["averagePrice"].as_f64(), Some(100.0));
    }

    #[test]
    fn unmeasured_order_overflow_withholds_the_average_but_keeps_measured_fills() {
        let mut activities = Activities::default();
        activities.note_fills(&[fill("a", "f", 1.0, 100.0)]);
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 1.0)]);
        assert_eq!(
            algo(&activities, "t", "twap")["averagePrice"].as_f64(),
            Some(100.0)
        );
        let ids: Vec<_> = (0..=AWAITED_ORDERS)
            .map(|n| format!("never-seen-{n}"))
            .collect();
        activities.observe("algo:orders", &json!({"id":"t","orderIds":ids}).to_string());
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 1.0)]);
        let job = &activities.orders["t"];
        assert_eq!(job.awaited.len(), AWAITED_ORDERS);
        assert!(job.incomplete);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some(1.0));
        assert_eq!(row["averagePrice"], Value::Null);
    }

    #[test]
    fn held_order_overflow_is_bounded_and_withholds_the_average() {
        let mut activities = Activities::default();
        let ids: Vec<String> = (0..=HELD_ORDERS).map(|n| format!("h{n}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        // Every order stays open in the book, so none of them may retire.
        let book: Vec<_> = refs.iter().map(|id| order(id, "open", 0.0)).collect();
        for chunk in refs.chunks(AWAITED_ORDERS) {
            activities.update(json!([]), twap(chunk), &book);
        }
        let job = &activities.orders["t"];
        assert_eq!(job.held.len(), HELD_ORDERS);
        assert!(job.awaited.is_empty());
        assert!(job.incomplete);
        assert_eq!(algo(&activities, "t", "twap")["averagePrice"], Value::Null);
    }

    #[test]
    fn a_stopped_chase_settling_its_cancel_is_not_running() {
        let mut activities = Activities::default();
        let mut rows = chase(&["a"]);
        activities.update(rows.clone(), json!([]), &[order("a", "open", 0.0)]);
        assert_eq!(algo(&activities, "c", "chaser")["status"], "running");
        rows[0]["isStopped"] = json!(true);
        rows[0]["stopReason"] = json!("User cancelled");
        // Its cancel may retry for minutes while the row stays in the book.
        for _ in 0..3 {
            activities.update(rows.clone(), json!([]), &[order("a", "open", 0.0)]);
            let row = algo(&activities, "c", "chaser");
            assert_eq!(row["status"], "unknown");
            assert_eq!(row["endsAt"], Value::Null);
        }
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"User cancelled","filled":0}"#,
        );
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(algo(&activities, "c", "chaser")["status"], "stopped");
    }

    #[test]
    fn progress_after_the_host_stopped_never_revives_a_row() {
        let mut activities = Activities::default();
        let exec = json!({"jobId":"e","algoType":"exec","symbol":"BTCUSDT","status":"running",
            "completedSteps":0,"updatedAt":crate::accounts::now_ms()});
        activities.observe("algo:activity", &exec.to_string());
        activities.update(json!([]), twap(&[]), &[]);
        activities.invalidate();
        // One step of `wait 1s; wait 10m` finishes while its chases settle.
        let mut progress = exec.clone();
        progress["completedSteps"] = json!(1);
        activities.observe("algo:activity", &progress.to_string());
        activities.observe(
            "twap:stateUpdate",
            r#"{"t":{"options":{"side":"buy","activeMarket":{"symbol":"BTCUSDT"}},
                "state":{"status":"running","size":2}}}"#,
        );
        activities.observe(
            "algo:start",
            r#"{"id":"c","symbol":"BTCUSDT","side":"buy","size":1}"#,
        );
        activities.update(chase(&[]), twap(&[]), &[]);
        for (id, kind) in [("e", "exec"), ("t", "twap"), ("c", "chaser")] {
            assert_eq!(algo(&activities, id, kind)["status"], "unknown", "{id}");
        }
        assert!(activities.active_execs().is_empty());
        // A genuine terminal observation still refines it.
        progress["status"] = json!("failed");
        activities.observe("algo:activity", &progress.to_string());
        assert_eq!(algo(&activities, "e", "exec")["status"], "failed");
    }

    #[test]
    fn a_completion_confirming_the_measured_quantity_keeps_its_average() {
        let mut activities = Activities::default();
        activities.note_fills(&[fill("a", "f", 1.0, 100.0)]);
        let rows = json!([{"id":"c","symbol":"BTCUSDT","side":"buy","size":2,"filled":1,
            "currentOrderIds":["a"]}]);
        activities.update(rows, json!([]), &[order("a", "open", 1.0)]);
        assert_eq!(
            algo(&activities, "c", "chaser")["averagePrice"].as_f64(),
            Some(100.0)
        );
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"User cancelled","filled":1}"#,
        );
        let row = algo(&activities, "c", "chaser");
        assert_eq!(row["status"], "stopped");
        assert_eq!(row["averagePrice"].as_f64(), Some(100.0));
        // A different quantity is unpriced until the journal can price it.
        activities.observe(
            "chaser:complete",
            r#"{"id":"c","stopReason":"User cancelled","filled":1.5}"#,
        );
        assert_eq!(
            algo(&activities, "c", "chaser")["averagePrice"],
            Value::Null
        );
    }

    #[test]
    fn an_order_closed_before_its_executions_arrive_is_priced_once_they_do() {
        let mut activities = Activities::default();
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 0.0)]);
        // The engine reports it closed before the feed batch carrying its fill.
        activities.update(json!([]), twap(&[]), &[order("a", "closed", 1.0)]);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some(1.0));
        assert_eq!(row["averagePrice"], Value::Null);
        activities.note_fills(&[fill("a", "f", 1.0, 101.0)]);
        activities.update(json!([]), twap(&[]), &[]);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some(1.0));
        assert_eq!(row["averagePrice"].as_f64(), Some(101.0));
        let job = &activities.orders["t"];
        assert!(job.pricing.is_empty() && job.held.is_empty());
        assert!(activities.executions.is_empty());
    }

    #[test]
    fn unpriced_ended_orders_are_bounded_and_keep_their_quantity() {
        let mut activities = Activities::default();
        for n in 0..=PRICING_ORDERS {
            let id = format!("p{n}");
            activities.update(json!([]), twap(&[&id]), &[order(&id, "open", 0.0)]);
            activities.update(json!([]), twap(&[]), &[order(&id, "closed", 1.0)]);
        }
        let job = &activities.orders["t"];
        assert_eq!(job.pricing.len(), PRICING_ORDERS);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some((PRICING_ORDERS + 1) as f64));
        // The evicted order was folded unpriced: no later evidence can price the job.
        activities.note_fills(
            &(0..=PRICING_ORDERS)
                .map(|n| fill(&format!("p{n}"), &format!("f{n}"), 1.0, 100.0))
                .collect::<Vec<_>>(),
        );
        activities.update(json!([]), twap(&[]), &[]);
        assert!(activities.orders["t"].pricing.is_empty());
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some((PRICING_ORDERS + 1) as f64));
        assert_eq!(row["averagePrice"], Value::Null);
    }

    #[test]
    fn unrelated_executions_never_evict_a_tracked_orders_evidence() {
        let mut activities = Activities::default();
        activities.note_fills(&[fill("a", "f", 0.5, 100.0)]);
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 0.5)]);
        for n in 0..3 * EXECUTIONS {
            activities.note_fills(&[fill(&format!("other{n}"), &format!("x{n}"), 1.0, 1.0)]);
            assert!(activities.executions.len() <= EXECUTIONS);
        }
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 0.5)]);
        assert_eq!(
            algo(&activities, "t", "twap")["averagePrice"].as_f64(),
            Some(100.0)
        );
        assert!(!activities.orders["t"].incomplete);
    }

    #[test]
    fn tracked_evidence_past_its_budget_is_explicitly_incomplete() {
        let mut activities = Activities::default();
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 0.0)]);
        let fills: Vec<_> = (0..=EXECUTIONS)
            .map(|n| fill("a", &format!("f{n}"), 0.001, 100.0))
            .collect();
        activities.note_fills(&fills);
        assert!(activities.executions.is_empty());
        assert!(activities.orders["t"].incomplete);
        activities.update(json!([]), twap(&["a"]), &[order("a", "open", 0.5)]);
        let row = algo(&activities, "t", "twap");
        assert_eq!(row["filled"].as_f64(), Some(0.5));
        assert_eq!(row["averagePrice"], Value::Null);
    }
}
