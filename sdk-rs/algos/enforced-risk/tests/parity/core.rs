//! Runners for `parity/families.ts`: the policy core over generated books.

use super::book;
use super::wire::Wire;
use safe_cex_enforced_risk as er;
use safe_cex_enforced_risk::types::{
    AssumedFill, AutoStopOpeningOptions, AutoStopOptions, Candidate, ClassifyOptions,
    EntryStopAmend, GateMode, Leg, OrderSide, Position, PositionSide, StopSize,
    UnknownBracketEntry,
};

pub fn run(family: &str, input: &Wire) -> Option<Wire> {
    Some(match family {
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
            let auto_stop: Option<AutoStopOpeningOptions> = input.maybe("autoStop");
            Wire::of(&er::read_enforced_risk_budget(
                &book::build(input.get("book")),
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
        "autoStopPrice" => {
            let side: PositionSide = input.get("side").read();
            let options: AutoStopOptions = input.get("options").read();
            Wire::of(&er::auto_stop_price(
                &book::build(input.get("book")),
                side,
                &options,
            ))
        }
        "autoStopBook" => {
            let side: PositionSide = input.get("side").read();
            book::out(&er::auto_stop_book(
                &book::build(input.get("book")),
                side,
                input.get("price").num(),
            ))
        }
        "autoStopOpening" => {
            let side: PositionSide = input.get("side").read();
            let legs: Vec<Leg> = input.get("legs").read();
            let options: AutoStopOpeningOptions = input.get("options").read();
            Wire::of(&er::auto_stop_opening(
                &book::build(input.get("book")),
                side,
                &legs,
                &options,
            ))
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
