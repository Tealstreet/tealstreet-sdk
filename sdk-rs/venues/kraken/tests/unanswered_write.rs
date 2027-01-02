//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out, prepared_actions};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Method, Notice, Outcome};
use safe_cex_venue_kraken::Kraken;
use serde_json::{Value, json};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "PF_XBTUSD",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "PF_ETHUSD",
        size: 1.,
        price: 50.,
        resting: "502",
    },
];

#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (support::ready().0, support::NOW);
    let seen = getting_out(COINS, ready, |r| {
        (r.method == Method::Get).then(|| support::OPEN.into())
    });
    assert_gets_out(&seen);
}

fn ready() -> Engine<Kraken> {
    let (mut engine, _) = support::ready();
    COINS[0].seed(engine.store_mut());
    engine
}
fn send(engine: &mut Engine<Kraken>, command: u32, order: Value) -> Vec<Action> {
    let orders = vec![serde_json::from_value(order).unwrap()];
    let place = Command::PlaceOrders { command, orders };
    engine.handle(support::NOW, Event::Command(place));
    prepared_actions(engine, support::NOW)
}
fn accept(engine: &mut Engine<Kraken>, request: &HttpRequest, id: &str) -> Vec<Action> {
    let body = json!({"result":"success","sendStatus":{"order_id":id,"status":"placed"}});
    support::reply(engine, request, 200, &body.to_string());
    prepared_actions(engine, support::NOW)
}
fn placements(actions: &[Action]) -> Vec<&HttpRequest> {
    (actions.iter())
        .filter_map(|action| match action {
            Action::Http(request) if request.url.ends_with("sendorder") => Some(request),
            _ => None,
        })
        .collect()
}
fn done(actions: &[Action]) -> Vec<(u32, String)> {
    (actions.iter())
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandDone { command, result }) => {
                Some((*command, result.to_string()))
            }
            _ => None,
        })
        .collect()
}
fn refused(actions: &[Action]) -> Vec<(u32, Option<Outcome>)> {
    (actions.iter())
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command, error }) => {
                Some((*command, error.outcome))
            }
            _ => None,
        })
        .collect()
}
fn open() -> Value {
    json!({"symbol":"PF_XBTUSD","type":"limit","side":"buy","amount":1,"price":100})
}
fn close() -> Value {
    json!({"symbol":"PF_XBTUSD","type":"market","side":"sell","amount":1,"reduceOnly":true})
}

#[test]
fn a_late_answer_goes_to_the_opening_that_a_close_has_passed() {
    let mut engine = ready();
    let opening = send(&mut engine, 1, open());
    let closing = send(&mut engine, 2, close());
    let closed = accept(&mut engine, placements(&closing)[0], "close");
    assert_eq!(done(&closed), [(2, r#"["close"]"#.into())]);

    let answered = accept(&mut engine, placements(&opening)[0], "late");
    assert_eq!(done(&answered), [(1, r#"["late"]"#.into())]);
    let late = engine.store().order("late").expect("the opening is listed");
    assert_eq!((late.amount, late.price), (1., 100.));
    assert!(engine.store().order("close").is_none());
}

#[test]
fn a_second_close_of_the_same_size_waits_for_the_first() {
    let mut engine = ready();
    let first = send(&mut engine, 1, close());
    let second = send(&mut engine, 2, close());
    assert!(placements(&second).is_empty());
    let after = accept(&mut engine, placements(&first)[0], "close");
    assert_eq!(placements(&after).len(), 1);
}

/// An opening behind a write that ended without an answer is not sent, and the close beside it is.
#[test]
fn a_close_outlives_the_unanswered_opening_that_refuses_the_next_one() {
    let mut engine = ready();
    let opening = send(&mut engine, 1, open());
    let first = send(&mut engine, 2, close());
    assert!(placements(&send(&mut engine, 3, close())).is_empty());
    assert!(placements(&send(&mut engine, 4, open())).is_empty());
    let request = placements(&opening)[0].id;
    let error = "no answer";
    engine.handle(support::NOW, Event::HttpFailed { request, error });
    let ended = prepared_actions(&mut engine, support::NOW);
    assert!(placements(&ended).is_empty());
    assert_eq!(
        refused(&ended),
        [(1, Some(Outcome::Unknown)), (4, Some(Outcome::NotSent))]
    );
    let after = accept(&mut engine, placements(&first)[0], "close");
    assert_eq!(placements(&after).len(), 1);
}
