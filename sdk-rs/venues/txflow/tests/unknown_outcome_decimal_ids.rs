use safe_cex_engine::error::Partial;
use safe_cex_engine::{EngineUnknownOutcome, RequestId, Venue, VenueError};
use safe_cex_venue_txflow::TxFlow;

#[test]
fn short_non_decimal_ids_are_omitted() {
    let error = VenueError {
        partial: Some(Box::new(Partial {
            order_ids: vec!["cid-7".into(), "12ab".into(), "123".into()],
            total: None,
            failed_index: None,
        })),
        ..VenueError::default()
    };
    let event = TxFlow::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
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
