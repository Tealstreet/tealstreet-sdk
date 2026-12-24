use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
};
use safe_cex_engine::{EngineUnknownOutcome, Outcome, RequestId, Venue, VenueError};
use safe_cex_venue_asterdex::AsterDex;

#[test]
fn cancel_target_is_not_a_placed_order_id() {
    let row = |index, result| ElementOutcome {
        element: Element {
            index,
            client_order_id: None,
            role: None,
        },
        result,
    };
    let error = VenueError {
        outcome: Some(Outcome::Unknown),
        elements: Some(Box::new(ElementOutcomes(vec![
            row(
                0,
                ElementResult::Applied {
                    effect: AppliedEffect::Cancel,
                    target_order_id: Some("777".into()),
                    position_key: None,
                },
            ),
            row(
                1,
                ElementResult::Unknown {
                    error: Box::new(VenueError::new("x")),
                },
            ),
        ]))),
        ..VenueError::default()
    };
    let event = AsterDex::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
        now: 0.,
        command: 1,
        request: RequestId(1),
        status: Some(503),
        error: &error,
    });
    let placed = event
        .fields
        .iter()
        .find(|(k, _)| *k == "placedOrderIds")
        .unwrap();
    assert_eq!(
        placed.1.as_str(),
        Some(""),
        "cancelled target reported as placed"
    );
}
