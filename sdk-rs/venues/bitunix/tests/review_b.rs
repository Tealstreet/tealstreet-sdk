mod support;

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome, Response};
use support::*;

#[test]
fn non_2xx_venue_decoded_unknown_emits_once() {
    for status in [302, 404, 409] {
        let mut e = startup().0;
        let order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90500,"amount":0.002}"#,
        )
        .unwrap();
        e.handle(
            101.,
            Event::Command(Command::PlaceOrders {
                command: 9001,
                orders: vec![order],
            }),
        );
        let writes: Vec<_> = requests(&mut e)
            .into_iter()
            .filter(|r| r.method != Method::Get)
            .collect();
        e.handle(
            102.,
            Event::HttpResponse {
                request: writes[0].id,
                response: Response {
                    status,
                    headers: "",
                    body: r#"{"code":10001,"msg":"native result"}"#,
                },
            },
        );
        let actions = safe_cex_engine::test_support::prepared_now(&mut e);
        let failed = actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: 9001,
                error,
            }) => Some(error),
            _ => None,
        });
        assert_eq!(failed.unwrap().outcome, Some(Outcome::Unknown), "{status}");
        let events = actions
            .iter()
            .filter(|a| {
                matches!(a,
            Action::Notice(Notice::Event(ev)) if ev.code == "order.outcome_unknown")
            })
            .count();
        assert_eq!(events, 1, "status {status}: no telemetry");
    }
}

#[test]
fn batch_envelope_unknown_emits_once() {
    let mut e = startup().0;
    let order: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90500,"amount":0.002}"#,
    )
    .unwrap();
    e.handle(
        101.,
        Event::Command(Command::PlaceOrders {
            command: 9001,
            orders: vec![order.clone(), order],
        }),
    );
    let writes: Vec<_> = requests(&mut e)
        .into_iter()
        .filter(|r| r.method != Method::Get)
        .collect();
    assert!(writes[0].url.ends_with("batch_order"));
    e.handle(
        102.,
        Event::HttpResponse {
            request: writes[0].id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":20003,"msg":"native result"}"#,
            },
        },
    );
    let actions = safe_cex_engine::test_support::prepared_now(&mut e);
    // CommandFailed is Unknown; expect exactly one order.outcome_unknown event
    let failed = actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed {
            command: 9001,
            error,
        }) => Some(error),
        _ => None,
    });
    assert_eq!(failed.unwrap().outcome, Some(Outcome::Unknown));
    let events = actions
        .iter()
        .filter(|a| {
            matches!(a,
        Action::Notice(Notice::Event(ev)) if ev.code == "order.outcome_unknown")
        })
        .count();
    assert_eq!(events, 1);
}
