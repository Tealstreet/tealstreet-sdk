use safe_cex_venues::builder_fee::{AccountMode, BuilderFeeKind, builder_fee_decision};

#[test]
fn builder_fee_policy_by_venue_and_account_mode() {
    use AccountMode::{Public, Trading};
    use BuilderFeeKind::{AsterDex, Grvt, Hyperliquid, Lighter, None};

    for (venue, expected) in [
        ("hyperliquid", Hyperliquid),
        ("hyperliquidspot", Hyperliquid),
        ("lighter", Lighter),
        ("lighter-robinhood", Lighter),
        ("asterdex", AsterDex),
        ("grvt", Grvt),
        ("orderly", None),
        ("kodiakfi", None),
        ("mode", None),
        ("what", None),
        ("woofi", None),
        ("paradex", None),
        ("apexomni", None),
        ("derive", None),
        ("txflow", None),
        ("polymarket", None),
        ("unknown", None),
    ] {
        for mode in [Trading, Public] {
            let regular = if mode == Public { None } else { expected };
            assert_eq!(
                builder_fee_decision(venue, mode, false),
                regular,
                "{venue} {mode:?}"
            );
            assert_eq!(
                builder_fee_decision(venue, mode, true),
                None,
                "{venue} {mode:?}"
            );
        }
    }
}
