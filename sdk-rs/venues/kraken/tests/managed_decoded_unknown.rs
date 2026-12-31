mod support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::{NOW, ready_provider};

#[test]
fn managed_lane_decoded_unknown_emits_once_with_status() {
    let (mut engine, _) = ready_provider();
    engine.handle(NOW, Event::Command(Command::PlaceOrders {
        command: 7,
        orders: vec![serde_json::from_str(r#"{"symbol":"PF_XBTUSD","type":"limit","side":"buy","amount":0.123,"price":100}"#).unwrap()],
    }));
    let requests = support::requests(&mut engine);
    let request = requests
        .iter()
        .find(|r| r.url.ends_with("sendorder"))
        .expect("sendorder");
    support::reply(
        &mut engine,
        request,
        200,
        r#"{"result":"success","sendStatus":{"status":"futureStatus"}}"#,
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, NOW + 1.);
    assert!(actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(Outcome::Unknown))));
    let events: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(e)) if e.code == "order.outcome_unknown" => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1, "{actions:?}");
    assert!(
        events[0]
            .fields
            .contains(&("request", request.id.0.to_string().into()))
    );
    assert!(
        events[0].fields.contains(&("status", 200u16.into())),
        "{:?}",
        events[0].fields
    );
}
