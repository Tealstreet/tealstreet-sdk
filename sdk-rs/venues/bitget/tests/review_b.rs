mod support;
use safe_cex_engine::{EngineUnknownOutcome, RequestId, Venue, VenueError};
use safe_cex_venue_bitget::BitgetFutures;

#[test]
fn placed_ids_drop_short_non_decimal_ids() {
    let error = VenueError {
        partial: Some(Box::new(safe_cex_engine::error::Partial {
            order_ids: vec!["acct-7".into(), "x1".into(), "42".into()],
            total: None,
            failed_index: None,
        })),
        ..VenueError::default()
    };
    let event = BitgetFutures::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
        now: 0.,
        command: 1,
        request: RequestId(1),
        status: None,
        error: &error,
    });
    assert!(
        event.fields.contains(&("placedOrderIds", "42".into())),
        "{:?}",
        event.fields
    );
}
