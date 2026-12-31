mod spot_support;
use safe_cex_engine::{Action, Command, Event, LogEvent, Notice, Outcome, Response};
use spot_support::*;

fn place_then_answer(status: u16, body: &str) -> (Vec<LogEvent>, Option<Outcome>, u64) {
    let (mut e, _, _) = ready(false);
    let order = serde_json::from_str(
        r#"{"symbol":"XBT/USD","type":"limit","side":"buy","amount":1,"price":99}"#,
    )
    .unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![order],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    e.handle(
        NOW,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    let actions: Vec<_> = e.drain_plain().collect();
    let outcome = actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error.outcome),
        _ => None,
    });
    let events = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect();
    (events, outcome.flatten(), r.id.0)
}

#[test]
fn spot_answered_unknown_reports_once_with_its_status() {
    for (status, body) in [
        (503, "unavailable"),
        (200, r#"{"error":["EGeneral:Internal error"]}"#),
        (200, r#"{"error":[],"result":{}}"#),
    ] {
        let (events, outcome, request) = place_then_answer(status, body);
        assert_eq!(outcome, Some(Outcome::Unknown), "{status} {body}");
        assert_eq!(events.len(), 1, "{status} {body}: {events:?}");
        let fields = &events[0].fields;
        assert!(
            fields.contains(&("request", request.to_string().into())),
            "{fields:?}"
        );
        assert!(fields.contains(&("status", status.into())), "{fields:?}");
    }
}

#[test]
fn spot_refusal_reports_no_unknown() {
    let (events, outcome, _) = place_then_answer(200, r#"{"error":["EOrder:Insufficient funds"]}"#);
    assert_eq!(outcome, Some(Outcome::Rejected));
    assert!(events.is_empty(), "{events:?}");
}
