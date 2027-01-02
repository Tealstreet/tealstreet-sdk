//! What waits behind a spot buy that is never answered (TEAL-1372).
mod spot_support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out, prepared_actions};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome};
use safe_cex_venue_kraken::KrakenSpot;
use serde_json::{Value, json};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "XBT/USD",
        size: 1.,
        price: 100.,
        resting: "O-501",
    },
    Held {
        symbol: "ETH/USD",
        size: 1.,
        price: 50.,
        resting: "O-502",
    },
];

#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (spot_support::ready(false).0, spot_support::NOW);
    let seen = getting_out(COINS, ready, |r| {
        r.url.ends_with("Orders").then(|| spot_support::OPEN.into())
    });
    assert_gets_out(&seen);
}

type Spot = Engine<KrakenSpot>;
fn ready() -> Spot {
    spot_support::ready(false).0
}
fn run(engine: &mut Spot, command: Command) -> Vec<Action> {
    engine.handle(spot_support::NOW, Event::Command(command));
    prepared_actions(engine, spot_support::NOW)
}
fn send(engine: &mut Spot, command: u32, order: Value) -> Vec<Action> {
    let orders = vec![serde_json::from_value(order).unwrap()];
    run(engine, Command::PlaceOrders { command, orders })
}
fn answer(engine: &mut Spot, request: &HttpRequest, body: Value) -> Vec<Action> {
    spot_support::reply(engine, request, &body.to_string());
    prepared_actions(engine, spot_support::NOW)
}
fn accept(engine: &mut Spot, request: &HttpRequest, id: &str) -> Vec<Action> {
    answer(engine, request, json!({"error":[],"result":{"txid":[id]}}))
}
fn sent<'a>(actions: &'a [Action], path: &str) -> Vec<&'a HttpRequest> {
    (actions.iter())
        .filter_map(|action| match action {
            Action::Http(request) if request.url.ends_with(path) => Some(request),
            _ => None,
        })
        .collect()
}
fn placements(actions: &[Action]) -> Vec<&HttpRequest> {
    sent(actions, "AddOrder")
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
    json!({"symbol":"XBT/USD","type":"limit","side":"buy","amount":1,"price":99})
}
/// The account holds 2 XBT, so two of these are more than it can sell.
fn close() -> Value {
    json!({"symbol":"XBT/USD","type":"market","side":"sell","amount":1.5,"reduceOnly":true})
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
}

#[test]
fn a_second_sale_of_the_same_coins_waits_for_the_first() {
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
    engine.handle(spot_support::NOW, Event::HttpFailed { request, error });
    let ended = prepared_actions(&mut engine, spot_support::NOW);
    assert!(placements(&ended).is_empty());
    assert_eq!(
        refused(&ended),
        [(1, Some(Outcome::Unknown)), (4, Some(Outcome::NotSent))]
    );
    let after = accept(&mut engine, placements(&first)[0], "close");
    assert_eq!(placements(&after).len(), 1);
}

/// Requests sent close together can arrive in another order than their nonces.
#[test]
fn a_nonce_refusal_is_signed_again_once_for_a_cancel_or_a_close_and_never_for_an_opening() {
    let stale = || json!({"error":["EAPI:Invalid nonce"]});
    let cancel = Command::CancelOrders {
        command: 1,
        ids: vec!["O-100".into()],
    };
    let orders = vec![serde_json::from_value(close()).unwrap()];
    let close = Command::PlaceOrders { command: 1, orders };
    for (command, path) in [(cancel, "CancelOrder"), (close, "AddOrder")] {
        let mut engine = ready();
        let first = run(&mut engine, command);
        let again = answer(&mut engine, sent(&first, path)[0], stale());
        assert!(refused(&again).is_empty());
        let retry = sent(&again, path)[0];
        assert_ne!(retry.body, sent(&first, path)[0].body);
        let ended = answer(&mut engine, retry, stale());
        assert!(sent(&ended, path).is_empty());
        assert_eq!(refused(&ended), [(1, Some(Outcome::Rejected))]);
    }
    let mut engine = ready();
    let opening = send(&mut engine, 1, open());
    let ended = answer(&mut engine, placements(&opening)[0], stale());
    assert!(placements(&ended).is_empty());
    assert_eq!(refused(&ended), [(1, Some(Outcome::Rejected))]);
}
