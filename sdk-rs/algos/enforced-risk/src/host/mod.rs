//! TS: the web host's Auto SL maintainer, opening decision and planned stops (`apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion,PlannedStops}.ts`).

pub mod client_order_id;
#[cfg(test)]
mod fixtures;
pub mod maintainer;
pub mod messages;
pub mod opening;
pub mod owned_record;
pub mod planned_stops;
pub mod state;
pub mod telemetry;
