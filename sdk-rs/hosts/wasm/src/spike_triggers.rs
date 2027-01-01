//! Spike rules for TS hosts (TEAL-750): `safe_cex_enforced_risk::js::spike` across the boundary.
//! Shapes: `js/engine.d.mts`.
use safe_cex_enforced_risk::js::spike::SpikeHost;
use wasm_bindgen::prelude::*;

/// One account's spike rule engine.
#[wasm_bindgen]
pub struct SpikeEngineHost {
    inner: SpikeHost,
}

#[wasm_bindgen]
impl SpikeEngineHost {
    #[wasm_bindgen(constructor)]
    pub fn new(setup: &str) -> Result<SpikeEngineHost, JsError> {
        SpikeHost::new(setup)
            .map(|inner| SpikeEngineHost { inner })
            .map_err(|error| JsError::new(&error))
    }

    pub fn call(&mut self, input: &str) -> Result<String, JsError> {
        self.inner.call(input).map_err(|error| JsError::new(&error))
    }
}
