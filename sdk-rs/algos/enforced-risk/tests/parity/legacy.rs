//! The TypeScript oracle prices its seeded Auto SL cases at the legacy tick bound
//! (`parity/book.ts` `buildLegacyAutoStopBook`). `js::call` is the production op and applies the
//! real floor, so the harness sets the same bound on the case it hands over, never inside `call`.

use safe_cex_enforced_risk::js::wire::Wire;

/// A positive distance that rounds away at the reference price, so the tick bound stays in force.
pub const LEGACY_STOP_DISTANCE_PERCENT: f64 = f64::MIN_POSITIVE;

/// The families the oracle builds with `buildLegacyAutoStopBook`.
const LEGACY_FAMILIES: [&str; 3] = ["readEnforcedRiskBudget", "autoStopPrice", "autoStopOpening"];

/// `spec` with an enforced policy's floor at the legacy bound.
pub fn legacy_auto_stop_book(spec: &Wire) -> Wire {
    let mut spec = spec.clone();
    if let Wire::Obj(members) = &mut spec
        && let Some(Wire::Obj(policy)) = members.get_mut("policy")
        && matches!(policy.get("kind"), Some(Wire::Str(kind)) if kind == "enforced")
    {
        policy.insert(
            "minStopDistancePct".into(),
            Wire::Num(LEGACY_STOP_DISTANCE_PERCENT),
        );
    }
    spec
}

pub fn is_legacy_family(family: &str) -> bool {
    LEGACY_FAMILIES.contains(&family)
}

/// A legacy family's case as the oracle priced it.
pub fn legacy_auto_stop_case(input: &Wire) -> Wire {
    let mut input = input.clone();
    if let Wire::Obj(members) = &mut input
        && let Some(book) = members.get("book")
    {
        let legacy = legacy_auto_stop_book(book);
        members.insert("book".into(), legacy);
    }
    input
}
