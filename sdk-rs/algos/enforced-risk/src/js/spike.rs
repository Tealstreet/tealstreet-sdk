//! The spike engine over JSON (the wasm `SpikeEngineHost`): one [`SpikeHost`] per account, every engine
//! call through one entry. Shapes are documented in `sdk-rs/hosts/wasm/js/engine.d.mts`.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::spike::engine::{
    ActionResult, Firings, RecordResult, SpikeEngine, Standing, Step, Unfinished,
};
use crate::spike::plan::AccountView;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Setup {
    host: String,
    account: String,
    #[serde(default)]
    account_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    /// The host's monotonic milliseconds.
    now: f64,
    view: AccountView,
    call: Call,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Call {
    Configure {
        rules: Vec<Value>,
        firings: Firings,
    },
    SetSettingsCurrent {
        current: bool,
        revision: u64,
    },
    SetStanding {
        standing: Standing,
        takeover: bool,
    },
    Observe {
        symbol: String,
        #[serde(deserialize_with = "number_or_null")]
        last: Option<f64>,
    },
    ResetSymbol {
        symbol: String,
    },
    RecordResult {
        firing: String,
        result: RecordResult,
    },
    Resolve {
        id: u64,
        result: ActionResult,
    },
    // braces, or serde would let unknown fields through on these two
    OnAccount {},
    Tick {},
}

/// Named by `deserialize_with`, so a missing field is an error rather than null.
fn number_or_null<'de, D: Deserializer<'de>>(input: D) -> Result<Option<f64>, D::Error> {
    Option::deserialize(input)
}

/// What the host reads after a call.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    steps: Vec<Step>,
    next_wake: Option<f64>,
    watched_symbols: Vec<String>,
    unfinished: Vec<Unfinished>,
}

pub struct SpikeHost {
    engine: SpikeEngine,
}

impl SpikeHost {
    pub fn new(setup: &str) -> Result<Self, String> {
        let setup: Setup = serde_json::from_str(setup).map_err(|error| error.to_string())?;
        Ok(Self {
            engine: SpikeEngine::new(&setup.host, &setup.account, setup.account_key.as_deref()),
        })
    }

    pub fn call(&mut self, input: &str) -> Result<String, String> {
        let Input { now, view, call } =
            serde_json::from_str(input).map_err(|error| error.to_string())?;
        let engine = &mut self.engine;
        let steps = match call {
            Call::Configure { rules, firings } => engine.configure(&rules, &firings, &view, now),
            Call::SetSettingsCurrent { current, revision } => {
                engine.set_settings_current(current, revision, &view, now)
            }
            Call::SetStanding { standing, takeover } => {
                engine.set_standing(standing, takeover, now)
            }
            Call::Observe { symbol, last } => engine.observe(&symbol, last, &view, now),
            Call::ResetSymbol { symbol } => engine.reset_symbol(&symbol, now),
            Call::RecordResult { firing, result } => {
                engine.record_result(&firing, result, &view, now)
            }
            Call::Resolve { id, result } => engine.resolve(id, result, &view, now),
            Call::OnAccount {} => engine.on_account(&view, now),
            Call::Tick {} => engine.tick(&view, now),
        };
        serde_json::to_string(&Answer {
            steps,
            next_wake: engine.next_wake(),
            watched_symbols: engine.watched_symbols(),
            unfinished: engine.unfinished(),
        })
        .map_err(|error| error.to_string())
    }
}
