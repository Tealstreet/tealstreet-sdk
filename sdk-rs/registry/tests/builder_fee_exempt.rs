//! `builderFeeExempt` is one registry switch: it reaches every venue that attaches a
//! builder or integrator fee, and defaults off. Each venue's own tests pin what the
//! flag removes from the order and its approval reads.
#![cfg(all(
    feature = "asterdex",
    feature = "grvt",
    feature = "hyperliquid",
    feature = "lighter"
))]

use safe_cex_engine::{Engine, Venue};
use safe_cex_venues::{EngineOptions, Visit, build};
use std::any::Any;

struct Exempt;
impl Visit for Exempt {
    type Output = bool;
    fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> bool {
        let venue = engine.venue() as &dyn Any;
        if let Some(v) = venue.downcast_ref::<safe_cex_venue_hyperliquid::Hyperliquid>() {
            v.builder_fee_exempt()
        } else if let Some(v) = venue.downcast_ref::<safe_cex_venue_lighter::Lighter>() {
            v.builder_fee_exempt()
        } else if let Some(v) = venue.downcast_ref::<safe_cex_venue_asterdex::AsterDex>() {
            v.builder_fee_exempt()
        } else if let Some(v) = venue.downcast_ref::<safe_cex_venue_grvt::Grvt>() {
            v.builder_fee_exempt()
        } else {
            panic!("not a builder-fee venue")
        }
    }
}

const FEE_VENUES: [&str; 6] = [
    "hyperliquid",
    "hyperliquidspot",
    "lighter",
    "lighter-robinhood",
    "asterdex",
    "grvt",
];

fn exempt(venue: &str, raw: serde_json::Value) -> bool {
    let options: EngineOptions = serde_json::from_value(raw).unwrap();
    build(
        venue,
        options,
        Some(safe_cex_engine::test_support::seeded_entropy(3)),
        Exempt,
    )
    .unwrap()
}

#[test]
fn the_one_engine_switch_reaches_every_builder_fee_venue() {
    for venue in FEE_VENUES {
        assert!(
            exempt(
                venue,
                serde_json::json!({"publicDataOnly": true, "builderFeeExempt": true})
            ),
            "{venue}"
        );
        assert!(
            !exempt(
                venue,
                serde_json::json!({"publicDataOnly": true, "builderFeeExempt": false})
            ),
            "{venue}"
        );
        assert!(
            !exempt(venue, serde_json::json!({"publicDataOnly": true})),
            "{venue} defaults to charging the fee"
        );
    }
}
