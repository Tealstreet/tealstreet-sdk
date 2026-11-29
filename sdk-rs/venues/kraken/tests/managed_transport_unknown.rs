#[allow(dead_code)]
mod support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::{NOW, ready, ready_provider};

fn place_then_fail(provider: bool, status: Option<u16>) -> (usize, Option<Outcome>) {
    let (mut engine, _) = if provider { ready_provider() } else { ready() };
    engine.handle(NOW, Event::Command(Command::PlaceOrders {
        command: 7,
        orders: vec![serde_json::from_str(r#"{"symbol":"PF_XBTUSD","type":"limit","side":"buy","amount":0.123,"price":100}"#).unwrap()],
    }));
    let requests = support::requests(&mut engine);
    let request = requests
        .iter()
        .find(|r| r.url.ends_with("sendorder"))
        .expect("sendorder");
    match status {
        None => engine.handle(
            NOW,
            Event::HttpFailed {
                request: request.id,
                error: "reset",
            },
        ),
        Some(status) => support::reply(&mut engine, request, status, "{}"),
    }
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, NOW + 1.);
    let events = actions
        .iter()
        .filter(|a| {
            matches!(a,
        Action::Notice(Notice::Event(e)) if e.code == "order.outcome_unknown")
        })
        .count();
    let outcome = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.outcome),
            _ => None,
        })
        .flatten();
    (events, outcome)
}

#[test]
fn managed_lane_transport_unknown_emits_once() {
    let mut seen = vec![];
    for provider in [false, true] {
        for status in [None, Some(503)] {
            let (events, outcome) = place_then_fail(provider, status);
            seen.push((provider, status, events, outcome));
        }
    }
    assert!(
        seen.iter()
            .all(|(_, _, events, outcome)| *events == 1 && *outcome == Some(Outcome::Unknown)),
        "{seen:?}"
    );
}
