//! Runners for `parity/families.ts`: the policy core over generated books.

use super::book;
use super::leaf::obj;
use super::wire::Wire;
use safe_cex_enforced_risk as er;
use safe_cex_enforced_risk::types::{
    AmendMode, AssumedFill, AutoStopOpeningOptions, AutoStopOptions, Candidate, ClassifyOptions,
    EntryStopAmend, GateMode, Leg, OrderSide, Position, PositionSide, StopSize,
    UnknownBracketEntry,
};
use safe_cex_enforced_risk::types::{
    Book, BracketEntry, HostFn, Order, OwnsEntryBracket, OwnsStop, WorkingEntry,
};
use std::rc::Rc;

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &[
    "isWorkingOpeningOrder",
    "classifyExposure",
    "decideEnforcedRisk",
    "enforceOpeningRisk",
    "readEnforcedRiskBudget",
    "readEnforcedRiskVenueFloor",
    "maxLossStopPrice",
    "maxLossStopPriceEdge",
    "autoStopPrice",
    "autoStopBook",
    "autoStopOpening",
    "autoStopOpeningFloor",
    "autoStopPriceFloor",
    "decideEntryStopAmend",
    "decideStopEdit",
    "decideStopCloser",
    "decideStopSmaller",
    "decideOpeningAmend",
    "partialBesideFull",
    "unknownBracketMessage",
    "beyondUnknownMessage",
];

pub fn run(family: &str, input: &Wire) -> Option<Wire> {
    Some(match family {
        "decideStopEdit" | "decideStopCloser" | "decideStopSmaller" => {
            Wire::of(&er::decide_stop_edit(
                &book::build(input.get("book")),
                input.get("side").read(),
                &input.get("edit").read(),
                input.get("mode").read(),
            ))
        }
        "decideOpeningAmend" => Wire::of(&er::decide_opening_amend(
            &book::build(input.get("book")),
            &input.get("amend").read(),
            input.get("mode").read(),
        )),
        "partialBesideFull" => {
            let built = book::build(input.get("book"));
            let side: PositionSide = input.get("side").read();
            let candidate: Candidate = input.get("candidate").read();
            obj([
                (
                    "opening",
                    Wire::of(&er::enforce_opening_risk(&built, &candidate, GateMode::Cap)),
                ),
                (
                    "budget",
                    Wire::of(&er::read_enforced_risk_budget(&built, side, None, None)),
                ),
                (
                    "edit",
                    Wire::of(&er::decide_stop_edit(
                        &built,
                        side,
                        &input.get("edit").read(),
                        AmendMode::Refuse,
                    )),
                ),
            ])
        }
        "isWorkingOpeningOrder" => {
            let built = book::build(input.get("book"));
            let index = input.get("index").num() as usize;
            let side: OrderSide = input.get("side").read();
            match built.orders.get(index) {
                Some(order) => Wire::Bool(er::is_working_opening_order(
                    order,
                    side,
                    built.leg_of.as_ref(),
                )),
                None => Wire::Null,
            }
        }
        "classifyExposure" => {
            let spec = input.get("book");
            let candidate: Candidate = input.get("candidate").read();
            let positions: Vec<Position> = spec.get("positions").read();
            let market = spec.get("ctx").get("market").read();
            let options: ClassifyOptions = input.get("options").read();
            Wire::of(&er::classify_exposure(
                &candidate, &positions, &market, &options,
            ))
        }
        "decideEnforcedRisk" => {
            let candidate: Candidate = input.get("candidate").read();
            Wire::of(&er::decide_enforced_risk(
                &book::build(input.get("book")),
                &candidate,
            ))
        }
        "enforceOpeningRisk" => {
            let candidate: Candidate = input.get("candidate").read();
            let mode: GateMode = input.get("mode").read();
            Wire::of(&er::enforce_opening_risk(
                &book::build(input.get("book")),
                &candidate,
                mode,
            ))
        }
        "readEnforcedRiskBudget" => {
            let side: PositionSide = input.get("side").read();
            let assumed: Option<AssumedFill> = input.maybe("assumedFill");
            let built = book::build_for_legacy_auto_stop(input.get("book"));
            let auto_stop = input.opt("autoStop").filter(|w| !w.is_null()).map(|w| {
                let mut options: AutoStopOpeningOptions = w.read();
                (options.owns_stop, options.owns_entry_bracket) = ownership(&built, w);
                options
            });
            Wire::of(&er::read_enforced_risk_budget(
                &built,
                side,
                assumed.as_ref(),
                auto_stop.as_ref(),
            ))
        }
        "readEnforcedRiskVenueFloor" => {
            let side: PositionSide = input.get("side").read();
            Wire::of(&er::read_enforced_risk_venue_floor(
                &book::build(input.get("book")),
                side,
            ))
        }
        "maxLossStopPrice" => {
            let side: PositionSide = input.get("side").read();
            let size: Option<StopSize> = input.maybe("nativeSize");
            Wire::of(&er::max_loss_stop_price(
                &book::build(input.get("book")),
                side,
                input.get("stopOrderId").str(),
                size,
            ))
        }
        "maxLossStopPriceEdge" => {
            let side: PositionSide = input.get("side").read();
            Wire::of(&er::max_loss_stop_price(
                &book::build(input.get("book")),
                side,
                input.get("stopOrderId").str(),
                input.maybe::<StopSize>("nativeSize"),
            ))
        }
        "autoStopPrice" => {
            let side: PositionSide = input.get("side").read();
            let built = book::build_for_legacy_auto_stop(input.get("book"));
            let mut options: AutoStopOptions = input.get("options").read();
            (options.owns_stop, options.owns_entry_bracket) =
                ownership(&built, input.get("options"));
            Wire::of(&er::auto_stop_price(&built, side, &options))
        }
        "autoStopBook" => {
            let side: PositionSide = input.get("side").read();
            let built = book::build(input.get("book"));
            let mut options: AutoStopOptions = input.get("options").read();
            (options.owns_stop, options.owns_entry_bracket) =
                ownership(&built, input.get("options"));
            book::out(&er::auto_stop_book(
                &built,
                side,
                input.get("price").num(),
                &options,
            ))
        }
        "autoStopOpening" => {
            let side: PositionSide = input.get("side").read();
            let legs: Vec<Leg> = input.get("legs").read();
            let built = book::build_for_legacy_auto_stop(input.get("book"));
            let mut options: AutoStopOpeningOptions = input.get("options").read();
            (options.owns_stop, options.owns_entry_bracket) =
                ownership(&built, input.get("options"));
            Wire::of(&er::auto_stop_opening(&built, side, &legs, &options))
        }
        "autoStopOpeningFloor" => {
            let side: PositionSide = input.get("side").read();
            let legs: Vec<Leg> = input.get("legs").read();
            let built = book::build(input.get("book"));
            let mut options: AutoStopOpeningOptions = input.get("options").read();
            (options.owns_stop, options.owns_entry_bracket) =
                ownership(&built, input.get("options"));
            let floor = match er::auto_stop_add_floor(&built, side) {
                Some((price, percent)) => {
                    obj([("price", Wire::Num(price)), ("percent", Wire::Num(percent))])
                }
                None => Wire::Null,
            };
            obj([
                ("floor", floor),
                (
                    "opening",
                    Wire::of(&er::auto_stop_opening(&built, side, &legs, &options)),
                ),
            ])
        }
        "autoStopPriceFloor" => {
            let side: PositionSide = input.get("side").read();
            let built = book::build(input.get("book"));
            let mut options: AutoStopOptions = input.get("options").read();
            options.candidate_legs = Some(input.get("legs").read());
            (options.owns_stop, options.owns_entry_bracket) =
                ownership(&built, input.get("options"));
            Wire::of(&er::auto_stop_price(&built, side, &options))
        }
        "decideEntryStopAmend" => {
            let side: PositionSide = input.get("side").read();
            let edit: EntryStopAmend = input.get("edit").read();
            Wire::of(&er::decide_entry_stop_amend(
                &book::build(input.get("before")),
                &book::build(input.get("after")),
                side,
                &edit,
            ))
        }
        "unknownBracketMessage" => {
            let entries: Option<Vec<UnknownBracketEntry>> = input.maybe("entries");
            Wire::Str(er::unknown_bracket_message(entries.as_deref()))
        }
        "beyondUnknownMessage" => {
            let entries: Option<Vec<UnknownBracketEntry>> = input.maybe("entries");
            Wire::Str(er::beyond_unknown_message(entries.as_deref()))
        }
        _ => return None,
    })
}

/// The active-floor shapes `autoStopOpeningFloor` must keep drawing (TEAL-828): a cap the floor caused, one
/// at the floor that admits as many whole lots as without it, caps with the floor exactly on or between
/// ticks, the short-side reference 2.2 at tick 0.001 whose stop is 2.211, a floor past a learned venue
/// band priced at the floor, and a floor past the liquidation buffer answered `liquidation`.
pub const FLOOR_SHAPES: &[&str] = &[
    "floorCapsSize",
    "floorKeepsWholeLots",
    "floorCapsOnTick",
    "floorCapsBetweenTicks",
    "shortFloorAt2.211",
    "floorPastBand",
    "floorPastLiquidation",
    "floorNamesNoFit",
    "floorNamesRefusal",
];

/// The core's trade-room refusals (`TRADE_ROOM_REFUSALS`), as the oracle spells them.
const TRADE_ROOM_REASONS: [&str; 4] = [
    "overRisked",
    "noStop",
    "notFullyStopped",
    "needsAttachedStop",
];

/// Which `FLOOR_SHAPES` one oracle case is: read from the TypeScript's own answer, and for
/// `floorPastBand` from the draw's forced `edge`, which set the learned band nearer than the floor.
pub fn floor_shapes(family: &str, input: &Wire, expected: &Wire) -> Vec<&'static str> {
    let floor = expected.get("floor");
    let opening = expected.get("opening");
    if family != "autoStopOpeningFloor" || floor.is_null() {
        return Vec::new();
    }
    // TEAL-844: no size fits under the floor, and the smallest fits without it
    if opening.opt("minStopDistancePct").is_some() {
        match opening.get("kind").str() {
            "none" if opening.get("reason").str() == "noFit" => return vec!["floorNamesNoFit"],
            "refused"
                if TRADE_ROOM_REASONS.contains(&opening.get("reason").str())
                    && opening.get("price").num() == floor.get("price").num() =>
            {
                return vec!["floorNamesRefusal"];
            }
            _ => {}
        }
    }
    if opening.get("kind").str() == "none" {
        return match opening.get("reason").str() {
            "liquidation" => vec!["floorPastLiquidation"],
            _ => Vec::new(),
        };
    }
    if opening.get("kind").str() != "price" {
        return Vec::new();
    }
    let attributed = opening.opt("minStopDistancePct").is_some();
    let capped = opening.get("sentSize").num() < opening.get("requestedSize").num();
    let at_floor = opening.get("price").num() == floor.get("price").num();
    let mut shapes = Vec::new();
    if attributed {
        shapes.push("floorCapsSize");
        match input.get("grid").str() {
            "exact" => shapes.push("floorCapsOnTick"),
            "between" => shapes.push("floorCapsBetweenTicks"),
            _ => {}
        }
    } else if at_floor && capped {
        shapes.push("floorKeepsWholeLots");
    }
    if at_floor && input.opt("edge").is_some_and(|edge| edge.str() == "band") {
        shapes.push("floorPastBand");
    }
    if input.get("side").str() == "short" && floor.get("price").num() == 2.211 {
        shapes.push("shortFloorAt2.211");
    }
    shapes
}

/// `families.ts`' `owned`: the ownership tables as the host predicates, an extra entry by identity.
fn ownership(built: &Book, options: &Wire) -> (Option<OwnsStop>, Option<OwnsEntryBracket>) {
    let Some(tables) = options.opt("ownership") else {
        return (None, None);
    };
    let ids = |key: &str| -> Vec<String> { tables.get(key).read() };
    let stops = ids("stops");
    let entry_orders = ids("entryOrders");
    let entry_indexes: Vec<usize> = tables.get("entryIndexes").read();
    let entries: Vec<Rc<WorkingEntry>> = built.extra_entries.clone().unwrap_or_default();
    let owns_stop: OwnsStop = HostFn(Rc::new(move |order: &Order| stops.contains(&order.id)));
    let owns_entry: OwnsEntryBracket =
        HostFn(Rc::new(move |entry: BracketEntry<'_>| match entry {
            BracketEntry::Order(order) => entry_orders.contains(&order.id),
            BracketEntry::Entry(entry) => entries
                .iter()
                .position(|known| std::ptr::eq(Rc::as_ptr(known), entry))
                .is_some_and(|index| entry_indexes.contains(&index)),
        }));
    (Some(owns_stop), Some(owns_entry))
}
