//! TS: the web host's Auto SL maintainer and opening decision (`apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion}.ts`).

pub mod client_order_id;
#[cfg(test)]
mod fixtures;
pub mod maintainer;
pub mod messages;
pub mod opening;
pub mod owned_record;
pub mod state;
pub mod telemetry;
