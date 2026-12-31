//! Enforced risk mode (TEAL-452, TEAL-657): a port of `@tealstreet/script-api-core`'s
//! `order/enforcedRisk*.ts` policy. The TypeScript is the parity oracle: outputs match it exactly,
//! floats bit for bit and strings byte for byte. Pure: no clock, threads or I/O, so it links into wasm.

pub mod attached_legs;
pub mod cli_gate;
pub mod cli_ledger;
pub mod core;
pub mod currency;
pub mod host;
pub mod js;
pub mod landed_fills;
pub mod messages;
pub mod native_size_text;
pub mod port;
pub mod reservations;
pub mod settings;
pub mod spike;
pub mod stop_trigger;
pub mod types;
pub mod venues;
pub mod walk;

pub use crate::core::ENFORCED_RISK_FALLBACK_TAKER_FEE;
pub use crate::core::auto_stop::{
    AUTO_STOP_MAX_ADVERSE_MOVE_BPS, AUTO_STOP_ORDER_ID, AUTO_STOP_REMAINDER_ORDER_ID,
    DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS, auto_stop_add_floor, auto_stop_book,
    auto_stop_entry_bracket_movable, auto_stop_opening, auto_stop_price,
};
pub use crate::core::budget::{
    max_loss_stop_price, read_enforced_risk_budget, read_enforced_risk_venue_floor,
};
pub use crate::core::decide::{
    beyond_unknown_message, decide_enforced_risk, enforce_opening_risk, unknown_bracket_message,
};
pub use crate::core::entry_stop::decide_entry_stop_amend;
pub use crate::core::exposure::{classify_exposure, is_working_opening_order};
pub use crate::core::opening_amend::decide_opening_amend;
pub use crate::core::stop_edit::decide_stop_edit;
pub use crate::stop_trigger::auto_stop_trigger;
