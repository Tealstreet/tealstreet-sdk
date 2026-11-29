use safe_cex_engine::error::Partial;
use safe_cex_engine::{EngineUnknownOutcome, RequestId, Venue, VenueError};
use safe_cex_venue_phemex::PhemexPerpetuals;

#[test]
fn failed_index_fallback_without_elements() {
    let error = VenueError {
        partial: Some(Box::new(Partial {
            order_ids: vec![],
            total: Some(5),
            failed_index: Some(3),
        })),
        ..VenueError::default()
    };
    let event = PhemexPerpetuals::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
        now: 0.,
        command: 1,
        request: RequestId(1),
        status: None,
        error: &error,
    });
    let indices = event
        .fields
        .iter()
        .find(|(k, _)| *k == "unknownIndices")
        .unwrap();
    assert_eq!(indices.1.as_str(), Some("3"));
}
