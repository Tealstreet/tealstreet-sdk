//! Page-owned state for planned stops, independent of the venue engine lifecycle.
use safe_cex_enforced_risk::{
    host::planned_stops::{PlannedStopTracker, SideKey, decide_hold},
    venues::attaches_stop_on_resting,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use wasm_bindgen::prelude::*;

fn decode<T: DeserializeOwned>(json: &str) -> Result<T, JsError> {
    serde_json::from_str(json).map_err(|error| JsError::new(&error.to_string()))
}

fn encode<T: Serialize>(value: &T) -> Result<String, JsError> {
    serde_json::to_string(value).map_err(|error| JsError::new(&error.to_string()))
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Command {
    HoldDecision {
        venue: String,
        side_open: Option<bool>,
        may_be_opening: bool,
        on_stop_side: bool,
    },
    AttachesStopOnResting {
        venue: String,
        conditional: bool,
    },
    NoteStopHeld {
        key: SideKey,
        price: f64,
    },
    NoteBracketConfirmed {
        key: SideKey,
    },
    Clear {
        key: SideKey,
    },
    Latch {
        key: SideKey,
        send_id: String,
    },
    IsLatched {
        key: SideKey,
    },
    LatchedSides {
        account: String,
    },
    Reconcile {
        key: SideKey,
        observation: safe_cex_enforced_risk::host::planned_stops::PlannedStopObservation,
    },
    Forget,
}

#[wasm_bindgen]
#[derive(Default)]
pub struct WasmPlannedStops(PlannedStopTracker);

#[wasm_bindgen]
impl WasmPlannedStops {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    /// JSON domain commands and effects, without an engine or any account credentials.
    pub fn command(&mut self, json: &str) -> Result<String, JsError> {
        let tracker = &mut self.0;
        match decode(json)? {
            Command::HoldDecision {
                venue,
                side_open,
                may_be_opening,
                on_stop_side,
            } => encode(&decide_hold(
                &venue,
                side_open,
                may_be_opening,
                on_stop_side,
            )),
            Command::AttachesStopOnResting { venue, conditional } => {
                encode(&attaches_stop_on_resting(&venue, conditional))
            }
            Command::NoteStopHeld { key, price } => {
                tracker.note_stop_held(key, price);
                Ok("null".into())
            }
            Command::NoteBracketConfirmed { key } => {
                tracker.note_bracket_confirmed(&key);
                Ok("null".into())
            }
            Command::Clear { key } => encode(&tracker.planned_stop_cleared(&key)),
            Command::Latch { key, send_id } => {
                tracker.latch_unconfirmed_stop(key, &send_id);
                Ok("null".into())
            }
            Command::IsLatched { key } => encode(&tracker.is_latched(&key)),
            Command::LatchedSides { account } => encode(&tracker.latched_sides(&account)),
            Command::Reconcile { key, observation } => {
                encode(&tracker.reconcile(&key, &observation))
            }
            Command::Forget => {
                tracker.forget();
                Ok("null".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planned_stops_wire_keeps_unknown_distinct_and_round_trips_effects() {
        let mut policy = WasmPlannedStops::new();
        assert_eq!(policy.command(r#"{"kind":"holdDecision","venue":"bybit","mayBeOpening":false,"onStopSide":true}"#).unwrap(), r#""send""#);
        assert_eq!(
            policy
                .command(
                    r#"{"kind":"attachesStopOnResting","venue":"bybitinverse","conditional":false}"#
                )
                .unwrap(),
            "true"
        );

        let key = r#"{"account":"primary","symbol":"BTCUSDT","side":"long"}"#;
        policy
            .command(&format!(
                r#"{{"kind":"noteStopHeld","key":{key},"price":41000}}"#
            ))
            .unwrap();
        assert_eq!(
            policy.command(&format!(r#"{{"kind":"reconcile","key":{key},"observation":{{"open":true,"fullyStopped":false,"covered":false,"coverKnown":false,"reducingStopRests":false,"sending":false,"autoStop":false,"heldSends":[]}}}}"#)).unwrap(),
            r#"[{"kind":"warnHeldNotPlaced","held":41000.0}]"#,
        );
    }
}
