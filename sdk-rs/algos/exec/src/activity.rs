//! Observes command-step completion without changing scheduling or trading outcomes.
use crate::{Host, positional, resolve};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
pub(super) struct Activities(HashMap<u64, Progress>);
struct Progress {
    total: usize,
    next: usize,
    completed: HashSet<usize>,
    active: BTreeMap<usize, (String, String)>,
    last: (String, String),
    dispatched: bool,
    failed: bool,
}
impl Activities {
    pub fn start(&mut self, id: u64, total: usize, host: &mut impl Host) {
        self.0.insert(
            id,
            Progress {
                total,
                next: 0,
                completed: HashSet::new(),
                active: BTreeMap::new(),
                last: (String::new(), String::new()),
                dispatched: false,
                failed: false,
            },
        );
        self.emit(id, host);
    }
    pub fn begin(
        &mut self,
        id: u64,
        text: &str,
        default_symbol: &str,
        store: &Value,
        host: &mut impl Host,
    ) -> usize {
        let Some(p) = self.0.get_mut(&id) else {
            return 0;
        };
        let args = positional(text);
        let symbol = args
            .iter()
            .skip(1)
            .find_map(|s| resolve(store, s))
            .unwrap_or_else(|| default_symbol.into());
        let side = args
            .iter()
            .take(2)
            .find(|s| matches!(s.as_str(), "buy" | "b" | "sell" | "s"))
            .map(String::as_str)
            .and_then(|s| match s {
                "buy" | "b" => Some("buy"),
                "sell" | "s" => Some("sell"),
                _ => None,
            })
            .unwrap_or("");
        let step = p.next;
        p.next += 1;
        p.active.insert(step, (symbol, side.into()));
        self.emit(id, host);
        step
    }
    /// A direct call's side names the orders it selects, not a direction it trades.
    pub fn context(
        &mut self,
        (id, step): (u64, usize),
        args: &Value,
        trades: bool,
        host: &mut impl Host,
    ) {
        let Some(p) = self.0.get_mut(&id) else { return };
        let Some(context) = p.active.get_mut(&step) else {
            return;
        };
        let mut order = &args[0];
        if order.is_array() {
            order = &order[0];
        }
        if let Some(symbol) = order["symbol"].as_str() {
            context.0 = symbol.into();
        }
        if let Some(side @ ("buy" | "sell")) = order["side"].as_str().filter(|_| trades) {
            context.1 = side.into();
        }
        self.emit(id, host);
    }
    pub fn complete(&mut self, (id, step): (u64, usize), failed: bool, host: &mut impl Host) {
        let Some(p) = self.0.get_mut(&id) else { return };
        if !p.completed.insert(step) {
            return;
        }
        p.failed |= failed;
        if let Some(context) = p.active.remove(&step) {
            p.last = context;
        }
        self.emit(id, host);
    }
    pub fn dispatched(&mut self, id: u64, failed: bool, host: &mut impl Host) {
        let Some(p) = self.0.get_mut(&id) else { return };
        p.dispatched = true;
        p.failed |= failed;
        self.emit(id, host);
    }
    pub fn abandon(&mut self, host: &mut impl Host) {
        let ids: Vec<_> = self.0.keys().copied().collect();
        for id in ids {
            if let Some(p) = self.0.get_mut(&id) {
                p.active.clear();
                p.dispatched = true;
                p.failed = true;
            }
            self.emit(id, host);
        }
    }
    fn emit(&mut self, id: u64, host: &mut impl Host) {
        let Some(p) = self.0.get(&id) else { return };
        let ended = p.dispatched && p.active.is_empty();
        let (symbol, side) = p
            .active
            .first_key_value()
            .map(|(_, c)| c)
            .unwrap_or(&p.last);
        host.activity(json!({"id":id, "completedSteps":p.completed.len(), "totalSteps":p.total,
            "currentStepSymbol":symbol, "currentStepSide":side,
            "status":if ended { if p.failed { "failed" } else { "completed" } } else { "running" }}));
        if ended {
            self.0.remove(&id);
        }
    }
}
