//! TS: the web host's Auto SL maintainer and opening decision (`apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion}.ts`).

pub mod client_order_id;
pub mod closed_trade;
#[cfg(test)]
mod closed_trade_tests;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod flat_side_tests;
#[cfg(test)]
mod gathered_stops_tests;
pub mod maintainer;
pub mod messages;
pub mod opening;
pub mod owned_record;
pub mod state;
pub mod telemetry;
