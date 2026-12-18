//! Enforced risk and Auto SL on this engine's account (TEAL-836): the policy crate reads the
//! account through the algos' port (`AlgoHost::read_store`), so a host passes only its synced
//! policy record and the order. All logic lives in `safe_cex_enforced_risk::host::account`; these
//! exports only cross the boundary. Shapes: `EnforcedRisk*` in `js/host.d.mts`.
use safe_cex_algos::AlgoStore;
use safe_cex_enforced_risk::host::account::{
    AutoStopRequest, OpeningRequest, decide_opening, plan_auto_stop,
};
use safe_cex_enforced_risk::port::StoreExtras;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::*;

use crate::WasmEngine;

/// What the policy reads beyond the port's store: option markets, which only the option families
/// (`product-semantics`) project.
fn extras_of(store: &AlgoStore) -> StoreExtras {
    #[cfg(any(feature = "binance", feature = "bybit"))]
    let option_symbols = store.option_symbols.iter().cloned().collect();
    #[cfg(not(any(feature = "binance", feature = "bybit")))]
    let option_symbols = {
        let _ = store;
        Vec::new()
    };
    StoreExtras {
        option_symbols,
        ..StoreExtras::default()
    }
}

impl WasmEngine {
    fn on_account<Q: DeserializeOwned, A: Serialize>(
        &self,
        request: &str,
        answer: impl FnOnce(&AlgoStore, &StoreExtras, &Q) -> A,
    ) -> Result<String, JsError> {
        let request: Q =
            serde_json::from_str(request).map_err(|error| JsError::new(&error.to_string()))?;
        let answered = self
            .algos
            .read_store(&*self.inner, |store| {
                answer(store, &extras_of(store), &request)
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
