//! TS: the web host's Auto SL maintainer, opening decision and planned stops (`apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion,PlannedStops}.ts`).

pub mod account;
pub mod client_order_id;
pub mod closed_trade;
#[cfg(test)]
mod closed_trade_tests;
#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod flat_side_tests;
#[cfg(test)]
mod gathered_stops_tests;
pub mod lease_key;
pub mod maintainer;
pub mod messages;
#[cfg(test)]
mod moving_stop_tests;
pub mod opening;
pub mod owned_record;
pub mod planned_stops;
#[cfg(test)]
mod refused_move_tests;
#[cfg(test)]
mod refused_stop_wording_tests;
pub mod saved_max_loss;
#[cfg(test)]
mod saved_max_loss_tests;
pub mod state;
pub mod telemetry;
