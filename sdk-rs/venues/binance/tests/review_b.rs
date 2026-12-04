use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementOutcomes, ElementResult};
use safe_cex_engine::{EngineUnknownOutcome, RequestId, Venue, VenueError};
use safe_cex_venue_binance::BinanceFutures;

#[test]
fn placed_ids_drop_short_non_decimal_ids() {
    let error = VenueError {
        elements: Some(Box::new(ElementOutcomes(vec![ElementOutcome {
            element: Element {
                index: 0,
                client_order_id: None,
                role: None,
            },
            result: ElementResult::Placed {
                order_ids: vec!["acct-7".into(), "x1".into(), "42".into()],
            },
        }]))),
        ..VenueError::default()
    };
    let event = BinanceFutures::unknown_outcome_telemetry().unwrap()(&EngineUnknownOutcome {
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
