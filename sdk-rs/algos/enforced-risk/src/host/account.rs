//! The account-port entry points (TEAL-836, TEAL-657 row 3b): an opening's admission and a side's
//! Auto SL plan, decided on the account's [`AlgoStore`] through the adapter every store-only host
//! shares (`port::read_trade` and `cli_gate::read_store_book`, as the CLI gate and the resident read
//! it). A host passes only its synced policy record and the order; the wasm engine exports both.

use std::collections::HashMap;
use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::maintainer::{CorePricing, StoreView, plan_side};
use super::messages::RuntimeMessage;
use super::opening::{
    AutoStopRefusalReason, OpeningDecision, OpeningOptions, decide_enforced_risk_opening,
};
use super::state::{AutoStopState, HostPosition};
use crate::cli_gate::read_store_book;
use crate::port::{StoreExtras, TradeRead, order_of, position_of, read_trade};
use crate::settings::{PlannedStops, resolve_enforced_risk_account, with_enforced_risk_defaults};
use crate::types::{
    AutoStopOpeningAt, AutoStopOrRefused, Book, Candidate, GateMode, Order, Outcome, PositionSide,
    WorkingEntry,
};

/// The account's synced policy record: each member is the stored `trade.*` settings value.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyRecord {
    /// `trade.enforcedRiskMode`.
    #[serde(default)]
    pub mode: Value,
    /// `trade.enforcedRiskPlannedStops`.
    #[serde(default)]
    pub planned_stops: PlannedStops,
    /// `trade.enforcedRiskAutoStopFrozen`.
    #[serde(default)]
    pub frozen: Value,
    /// `trade.enforcedRiskAutoStopExcluded`.
    #[serde(default)]
    pub excluded: Value,
    /// `trade.enforcedRiskAutoStopOwned`.
    #[serde(default)]
    pub owned: Value,
}

impl PolicyRecord {
    fn state(&self) -> AutoStopState {
        AutoStopState::new(
            with_enforced_risk_defaults(&self.mode),
            &self.owned,
            &self.frozen,
            &self.excluded,
        )
    }
}

/// An opening order to admit on `account`'s `symbol`. `now` is epoch ms.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningRequest {
    pub account: String,
    pub symbol: String,
    pub policy: PolicyRecord,
    pub candidate: Candidate,
    pub gate_mode: GateMode,
    #[serde(default)]
    pub preview: bool,
    pub now: f64,
    /// The host's openings sent but not in the store yet, which the gate reserves like resting ones.
    #[serde(default)]
    pub extra_entries: Vec<WorkingEntry>,
}

/// What [`decide_opening`] answers, tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[allow(clippy::large_enum_variant)] // one answer per call
pub enum OpeningAnswer {
    /// The store lists no such market yet.
    NoMarket,
    /// Auto SL refused the order before the gate saw it.
    Refuse {
        reason: AutoStopRefusalReason,
        message: RuntimeMessage,
    },
    /// The gate's outcome on the admitted candidate (its legs and attached stop as sent).
    Decision {
        outcome: Outcome,
        worded: Option<RuntimeMessage>,
        candidate: Candidate,
        auto_stop: Option<AutoStopOpeningAt>,
        auto_sized: bool,
    },
}

/// One side's Auto SL as the maintainer would price it now.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopRequest {
    pub account: String,
    pub symbol: String,
    pub side: PositionSide,
    pub policy: PolicyRecord,
    pub now: f64,
}

/// What [`plan_auto_stop`] answers, tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AutoStopAnswer {
    /// The store lists no such market yet.
    NoMarket,
    /// The account is not enforced, or the store cannot price the side yet.
    NotPlanned,
    Plan {
        result: AutoStopOrRefused,
        /// Whether the side holds a position; `None` while positions are not loaded.
        open: Option<bool>,
        /// The whole stop the maintainer would move.
        whole_stop_id: Option<String>,
        /// The frozen max loss record after this plan (`trade.enforcedRiskAutoStopFrozen`).
        frozen: Value,
    },
}

/// `symbol`'s position rows with their liquidation price, which the crate's `Position` does not
/// carry: TS reads the book's own rows (`book.positions`), so another symbol's liquidation never
/// bounds this one's stop.
fn host_positions(store: &AlgoStore, extras: &StoreExtras, symbol: &str) -> Vec<HostPosition> {
    store
        .positions
        .iter()
        .enumerate()
        .filter(|(_, p)| p.symbol == symbol)
        .map(|(i, p)| HostPosition {
            position: position_of(p, extras.contracts_native.get(i).copied().flatten()),
            liquidation_price: (p.liquidation_price.is_finite() && p.liquidation_price > 0.0)
                .then_some(p.liquidation_price),
        })
        .collect()
}

fn store_book(
    trade: &TradeRead,
    state: &AutoStopState,
    account: &str,
    policy: &PolicyRecord,
    extra_entries: &[WorkingEntry],
    now: f64,
) -> Book {
    read_store_book(
        trade,
        account,
        resolve_enforced_risk_account(&state.mode, account),
        Some(&policy.planned_stops),
        extra_entries.iter().cloned().map(Rc::new).collect(),
        now,
    )
}

/// TS: decideEnforcedRiskOpening, on the account as its store shows it.
pub fn decide_opening(
    store: &AlgoStore,
    extras: &StoreExtras,
    request: &OpeningRequest,
) -> OpeningAnswer {
    let Some(trade) = read_trade(store, extras, &request.symbol) else {
        return OpeningAnswer::NoMarket;
    };
    let state = request.policy.state();
    let account = request.account.as_str();
    let exchange = store.venue.as_str();
    let auto_stop_loss = state.auto_stop_active(account, Some(&trade.market), exchange);
    let book = store_book(
        &trade,
        &state,
        account,
        &request.policy,
        &request.extra_entries,
        request.now,
    );
    let positions = host_positions(store, extras, &request.symbol);
    let options = OpeningOptions {
        preview: request.preview,
        account,
        exchange_name: Some(exchange),
    };
    match decide_enforced_risk_opening(
        &state,
        &book,
        &request.candidate,
        request.gate_mode,
        auto_stop_loss,
        options,
        &positions,
        request.now,
    ) {
        OpeningDecision::Refuse { reason, message } => OpeningAnswer::Refuse { reason, message },
        OpeningDecision::Decision {
            outcome,
            worded,
            candidate,
            auto_stop,
            auto_sized,
        } => OpeningAnswer::Decision {
            outcome,
            worded,
            candidate,
            auto_stop,
            auto_sized,
        },
    }
}

/// TS: planSide for a held or resting side, on the account as its store shows it.
pub fn plan_auto_stop(
    store: &AlgoStore,
    extras: &StoreExtras,
    request: &AutoStopRequest,
) -> AutoStopAnswer {
    let Some(trade) = read_trade(store, extras, &request.symbol) else {
        return AutoStopAnswer::NoMarket;
    };
    let mut state = request.policy.state();
    let account = request.account.as_str();
    let book = store_book(&trade, &state, account, &request.policy, &[], request.now);
    let orders: Vec<Rc<Order>> = store.orders.iter().map(|o| Rc::new(order_of(o))).collect();
    let positions = host_positions(store, extras, &request.symbol);
    let native: HashMap<&str, f64> = store
        .orders
        .iter()
        .filter_map(|o| Some((o.id.as_str(), o.extra.as_ref()?.remaining_native?)))
        .collect();
    let remaining_native = |order: &Order| native.get(order.id.as_str()).copied();
    let loaded = store.loaded.unwrap_or_default();
    let view = StoreView {
        exchange_name: store.venue.as_str(),
        orders: &orders,
        positions: &positions,
        positions_loaded: loaded.positions,
        positions_complete: loaded.positions_complete,
        orders_loaded: loaded.orders,
        market: Some(&trade.market),
        live_book: Some(&book),
        remaining_native: &remaining_native,
    };
    let plan = plan_side(
        &CorePricing,
        &mut state,
        account,
        &view,
        &request.symbol,
        request.side,
        None,
        request.now,
    );
    match plan {
        Some(plan) => AutoStopAnswer::Plan {
            result: plan.result,
            open: plan.open,
            whole_stop_id: plan.whole.map(|o| o.id.clone()),
            frozen: state.frozen().clone(),
        },
        None => AutoStopAnswer::NotPlanned,
    }
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
