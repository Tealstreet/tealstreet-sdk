use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementOutcomes, ElementResult};
use safe_cex_engine::{EngineUnknownOutcome, RequestId, Venue, VenueError};
use safe_cex_venue_mexc::MexcFutures;

#[test]
fn short_non_decimal_ids_are_omitted() {
    let error = VenueError {
        elements: Some(Box::new(ElementOutcomes(vec![ElementOutcome {
            element: Element {
                index: 0,
                client_order_id: None,
                role: None,
            },
            result: ElementResult::Placed {
                order_ids: vec!["cid-7".into(), "12ab".into(), "123".into()],
            },
        }]))),
        ..VenueError::default()
    };
    let event = MexcFutures::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
        now: 0.,
        command: 1,
        request: RequestId(1),
        status: None,
        error: &error,
    });
    let placed = event
        .fields
        .iter()
        .find(|(k, _)| *k == "placedOrderIds")
        .unwrap();
    assert_eq!(placed.1.as_str(), Some("123"));
}
