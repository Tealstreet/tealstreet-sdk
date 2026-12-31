//! Enforced risk and Auto SL for TS hosts (TEAL-751): the policy crate over JSON, so the CLI runs
//! the one implementation through this engine. All logic, adapters included, lives in
//! `safe_cex_enforced_risk::js`; these exports only cross the boundary. Shapes: `js/engine.d.mts`.
use safe_cex_enforced_risk::js;
use wasm_bindgen::prelude::*;

/// One op of the crate: `{"ok": output}` or `{"error": message}`.
#[wasm_bindgen(js_name = enforcedRiskCall)]
pub fn enforced_risk_call(op: &str, input: &str) -> String {
    js::call(op, input)
}

/// The Auto SL maintainer's page state for one signed-in process.
#[wasm_bindgen]
pub struct AutoStopMaintainer {
    inner: js::maintainer::Maintainer,
}

#[wasm_bindgen]
impl AutoStopMaintainer {
    #[wasm_bindgen(constructor)]
    pub fn new(settings: &str) -> Result<AutoStopMaintainer, JsError> {
        js::maintainer::Maintainer::new(settings)
            .map(|inner| AutoStopMaintainer { inner })
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = setSettings)]
    pub fn set_settings(&mut self, settings: &str) -> Result<(), JsError> {
        self.inner
            .set_settings(settings)
            .map_err(|error| JsError::new(&error))
    }

    pub fn active(&self, input: &str) -> Result<bool, JsError> {
        self.inner
            .active(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = admitOrder)]
    pub fn admit_order(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .admit_order(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = algoStart)]
    pub fn algo_start(&self, input: &str) -> Result<String, JsError> {
        self.inner
            .algo_start(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = noteOwnEntry)]
    pub fn note_own_entry(&mut self, input: &str) -> Result<(), JsError> {
        self.inner
            .note_own_entry(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = noteTraderFullStop)]
    pub fn note_trader_full_stop(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .note_trader_full_stop(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = traderFullStopRefusal)]
    pub fn trader_full_stop_refusal(&self, input: &str) -> Result<String, JsError> {
        self.inner
            .trader_full_stop_refusal(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = restoreOwnAutoStops)]
    pub fn restore_own_auto_stops(&mut self, input: &str) -> Result<(), JsError> {
        self.inner
            .restore_own_auto_stops(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = noteStore)]
    pub fn note_store(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .note_store(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = noteSideAnswer)]
    pub fn note_side_answer(&mut self, input: &str) -> Result<bool, JsError> {
        self.inner
            .note_side_answer(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = endMaintenance)]
    pub fn end_maintenance(&mut self, input: &str) -> Result<(), JsError> {
        self.inner
            .end_maintenance(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = beginRound)]
    pub fn begin_round(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .begin_round(input)
            .map_err(|error| JsError::new(&error))
    }

    #[wasm_bindgen(js_name = beginTighten)]
    pub fn begin_tighten(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .begin_tighten(input)
            .map_err(|error| JsError::new(&error))
    }

    pub fn resolve(&mut self, input: &str) -> Result<String, JsError> {
        self.inner
            .resolve(input)
            .map_err(|error| JsError::new(&error))
    }

    pub fn waits(&self, input: &str) -> Result<String, JsError> {
        self.inner
            .waits(input)
            .map_err(|error| JsError::new(&error))
    }

    pub fn frozen(&self) -> String {
        self.inner.frozen()
    }

    pub fn excluded(&self) -> String {
        self.inner.excluded()
    }

    #[wasm_bindgen(js_name = takeOwnedRecord)]
    pub fn take_owned_record(&mut self) -> String {
        self.inner.take_owned_record()
    }

    #[wasm_bindgen(js_name = takeEvents)]
    pub fn take_events(&mut self) -> String {
        self.inner.take_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exports_cross_to_the_crate() {
        assert_eq!(
            enforced_risk_call(
                "restingSendId",
                r#"{"account":"a","symbol":"S","venueOrderId":"1"}"#
            ),
            format!(
                r#"{{"ok":{}}}"#,
                serde_json::to_string(&safe_cex_enforced_risk::reservations::resting_send_id(
                    "a", "S", "1"
                ))
                .unwrap()
            )
        );
        let mut maintainer =
            AutoStopMaintainer::new(r#"{"mode":{"enabled":true,"autoStopLoss":true}}"#).unwrap();
        assert!(
            !maintainer
                .active(r#"{"account":"main","market":null,"exchangeName":"bybit"}"#)
                .unwrap()
        );
        assert_eq!(maintainer.take_events(), "[]");
    }
}
