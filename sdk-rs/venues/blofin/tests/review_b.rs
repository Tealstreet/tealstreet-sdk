#[allow(dead_code)]
mod support;

use safe_cex_engine::{Action, Command, Event, Notice, Value};
use support::Harness;

#[test]
fn native_unknown_reports_http_status() {
    let mut h = Harness::new();
    h.seed();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_str(
                r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#,
            )
            .unwrap(),
        }),
    );
    h.collect();
    let request = h.take("batch-orders");
    h.respond(
        request,
        r#"{"code":"0","data":[{"orderId":"0","code":"103013","msg":"fixture"}]}"#,
    );
    let events: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(e)) if e.code == "order.outcome_unknown" => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1);
    assert!(
        events[0].fields.contains(&("status", Value::from(200u16))),
        "{:?}",
        events[0].fields
    );
}
