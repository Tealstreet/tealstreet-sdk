//! The price source an Auto SL stop triggers on (TEAL-755): mark wherever the venue offers it,
//! whatever the trader chose for their own stops. TS: `resolveEnforcedRiskStopTrigger`.

use safe_cex_engine::model::StopTriggerType;
use safe_cex_types::OrderStopTriggerType;
use safe_cex_types::exchange_metadata::get_exchange_metadata;

/// Mark where `exchange_name`'s metadata lists it. Otherwise None, which sends no source and so
/// keeps the venue's own default, as TS does: Apex Omni stays on index, Hyperliquid fixes mark,
/// Bitget's entry path defaults to mark. An unknown venue is None too.
pub fn auto_stop_trigger(exchange_name: &str) -> Option<StopTriggerType> {
    get_exchange_metadata(exchange_name, false)
        .ok()?
        .supported_tpsl_trigger_types
        .contains(&OrderStopTriggerType::MarkPrice)
        .then_some(StopTriggerType::MarkPrice)
}

#[cfg(test)]
#[path = "stop_trigger_tests.rs"]
mod tests;
