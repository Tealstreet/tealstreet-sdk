mod support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::{NOW, Plain, ready_provider};

fn unknown_events(actions: &[Action]) -> Vec<&safe_cex_engine::LogEvent> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(e)) if e.code == "order.outcome_unknown" => Some(e),
            _ => None,
        })
        .collect()
}

#[test]
fn review_provider_managed_transport_unknown_reports_once() {
    let (mut engine, _) = ready_provider();
    engine.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![serde_json::from_str(
            r#"{"symbol":"PF_XBTUSD","type":"limit","side":"buy","amount":0.123,"price":100}"#,
        ).unwrap()],
        }),
    );
    let requests = support::requests(&mut engine);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.ends_with("sendorder"));
    engine.handle(
        NOW,
        Event::HttpFailed {
            request: requests[0].id,
            error: "connection reset",
        },
    );
    let actions: Vec<_> = engine.drain_plain().collect();
    assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(Outcome::Unknown))).count(), 1);
    let events = unknown_events(&actions);
    assert_eq!(
        events.len(),
        1,
        "{:?}",
        events.iter().map(|e| &e.fields).collect::<Vec<_>>()
    );
}
