//! Enforced risk and Auto SL on this engine's account (TEAL-836): the policy crate reads the
//! account as the algos' port projects it (`AlgoHost::read_store`), so a host passes only its synced
//! policy record and the order. All logic lives in `safe_cex_enforced_risk::host::account`; these
//! exports only cross the boundary. Shapes: `EnforcedRisk*` in `js/host.d.mts`.
use safe_cex_algos::AlgoStore;
use safe_cex_enforced_risk::host::account::{
    AutoStopRequest, OpeningRequest, RiskSession, decide_opening, plan_auto_stop,
};
use safe_cex_enforced_risk::port::StoreExtras;
use safe_cex_engine::Store;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::WasmEngine;

thread_local! {
    /// Auto SL's memory between `enforcedRisk*` calls, one per module as the web keeps one per
    /// page: an engine replaced for the same account keeps its sightings and triggers.
    static RISK: std::cell::RefCell<RiskSession> = std::cell::RefCell::default();
}

#[cfg(test)]
pub(crate) fn risk_session_started() -> bool {
    RISK.with_borrow(RiskSession::is_started)
}

/// What the policy reads beyond the port's store, as the store frames carry it: the margin-coin
/// balances, the balance info (the engine's, else the algos' synced copy), the native position
/// sizes aligned with the projected positions, and option markets, which only the option families
/// (`product-semantics`) project.
fn extras_of(projected: &AlgoStore, engine: &Store, synced_info: &Value) -> StoreExtras {
    #[cfg(any(feature = "binance", feature = "bybit"))]
    let option_symbols = projected.option_symbols.iter().cloned().collect();
    #[cfg(not(any(feature = "binance", feature = "bybit")))]
    let option_symbols = {
        let _ = projected;
        Vec::new()
    };
    let balance_info = match engine.balance_info_json() {
        Some(info) => serde_json::from_str(info).ok(),
        None => (!synced_info.is_null()).then(|| synced_info.clone()),
    };
    StoreExtras {
        currency_balances: engine.currency_balances().map(<[_]>::to_vec),
        balance_info,
        contracts_native: (0..engine.positions().len())
            .map(|i| {
                engine
                    .position_output_extras(i)
                    .and_then(|extras| extras[0])
            })
            .collect(),
        option_symbols,
    }
}

impl WasmEngine {
    fn on_account<Q: DeserializeOwned, A: Serialize>(
        &self,
        request: &str,
        answer: impl FnOnce(&mut RiskSession, &AlgoStore, &StoreExtras, &Q) -> A,
    ) -> Result<String, JsError> {
        let request: Q =
            serde_json::from_str(request).map_err(|error| JsError::new(&error.to_string()))?;
        let engine = self
            .inner
            .store()
            .ok_or_else(|| JsError::new("engine has no account store"))?;
        let synced_info = self.store_frames.inputs.borrow().balance_info.clone();
        let answered = self
            .algos
            .read_store(&*self.inner, |store| {
                RISK.with_borrow_mut(|session| {
                    answer(
                        session,
                        store,
                        &extras_of(store, engine, &synced_info),
                        &request,
                    )
                })
            })
            .ok_or_else(|| JsError::new("engine has no account store"))?;
        serde_json::to_string(&answered).map_err(|error| JsError::new(&error.to_string()))
    }
}

#[wasm_bindgen]
impl WasmEngine {
    /// `EnforcedRiskOpeningRequest` JSON in, `EnforcedRiskOpeningAnswer` JSON out.
    #[wasm_bindgen(js_name = enforcedRiskOpening)]
    pub fn enforced_risk_opening(&self, request: &str) -> Result<String, JsError> {
        self.on_account::<OpeningRequest, _>(request, decide_opening)
    }

    /// `EnforcedRiskAutoStopRequest` JSON in, `EnforcedRiskAutoStopAnswer` JSON out.
    #[wasm_bindgen(js_name = enforcedRiskAutoStop)]
    pub fn enforced_risk_auto_stop(&self, request: &str) -> Result<String, JsError> {
        self.on_account::<AutoStopRequest, _>(request, plan_auto_stop)
    }
}
