mod spot_support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome, model::PlaceOrderOpts};
use spot_support::*;
#[test]
fn review_spot_transport_unknown_emits_one_outcome_unknown_event() {
    let (mut e, _, _) = ready(false);
    let order: PlaceOrderOpts = serde_json::from_str(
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
        Event::HttpFailed {
            request: r.id,
            error: "reset",
        },
    );
    let actions: Vec<_> = e.drain_plain().collect();
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error }) if error.outcome == Some(Outcome::Unknown))));
    let events = actions.iter().filter(|a| matches!(a, Action::Notice(Notice::Event(ev)) if ev.code == "order.outcome_unknown")).count();
    assert_eq!(events, 1);
}
