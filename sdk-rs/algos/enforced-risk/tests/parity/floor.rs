//! TEAL-828: the active-floor shapes the `autoStopOpeningFloor` draw must keep reaching, read
//! from the oracle's own answers. A generator change that stops reaching the binding floor would
//! otherwise compare nothing there.

use safe_cex_enforced_risk::js::wire::Wire;

/// The oracle's own answers are well formed; a missing field reads as a shape not drawn.
fn text(wire: &Wire) -> &str {
    wire.str().unwrap_or("")
}

fn number(wire: &Wire) -> f64 {
    wire.num().unwrap_or(f64::NAN)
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
        match text(opening.get("kind")) {
            "none" if text(opening.get("reason")) == "noFit" => return vec!["floorNamesNoFit"],
            "refused"
                if TRADE_ROOM_REASONS.contains(&text(opening.get("reason")))
                    && number(opening.get("price")) == number(floor.get("price")) =>
            {
                return vec!["floorNamesRefusal"];
            }
            _ => {}
        }
    }
    if text(opening.get("kind")) == "none" {
        return match text(opening.get("reason")) {
            "liquidation" => vec!["floorPastLiquidation"],
            _ => Vec::new(),
        };
    }
    if text(opening.get("kind")) != "price" {
        return Vec::new();
    }
    let attributed = opening.opt("minStopDistancePct").is_some();
    let capped = number(opening.get("sentSize")) < number(opening.get("requestedSize"));
    let at_floor = number(opening.get("price")) == number(floor.get("price"));
    let mut shapes = Vec::new();
    if attributed {
        shapes.push("floorCapsSize");
        match text(input.get("grid")) {
            "exact" => shapes.push("floorCapsOnTick"),
            "between" => shapes.push("floorCapsBetweenTicks"),
            _ => {}
        }
    } else if at_floor && capped {
        shapes.push("floorKeepsWholeLots");
    }
    if at_floor && input.opt("edge").is_some_and(|edge| text(edge) == "band") {
        shapes.push("floorPastBand");
    }
    if text(input.get("side")) == "short" && number(floor.get("price")) == 2.211 {
        shapes.push("shortFloorAt2.211");
    }
    shapes
}
