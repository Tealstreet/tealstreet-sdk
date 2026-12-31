//! Builder-fee decision shared with the web client through construction-rules.json.

/// LOCAL, COSIGNED and DELEGATED trading engines use the same fee policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccountMode {
    Trading,
    Public,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuilderFeeKind {
    None,
    AsterDex,
    Grvt,
    Hyperliquid,
    Lighter,
}

include!(concat!(env!("OUT_DIR"), "/builder_fee_rules.rs"));

/// Resolve the fee protocol once, after the engine's public-only mode is known.
pub fn builder_fee_decision(venue: &str, mode: AccountMode, exempt: bool) -> BuilderFeeKind {
    if apply_venue_rule(mode, exempt) {
        venue_fee_kind(venue)
    } else {
        BuilderFeeKind::None
    }
}
