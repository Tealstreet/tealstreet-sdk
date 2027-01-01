//! ApeX ends a waiting order with its stop loss or take profit, so naming only one of them cancels nothing (TEAL-1548).
use super::*;
use safe_cex_engine::Outcome;
use safe_cex_engine::error::{CANCEL_LINKED, ErrorKind};

const STOP: &str = "parent__stop_loss";
const TAKE: &str = "parent__take_profit";

fn waiting(filled: f64) -> TestEngine {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, filled, "OPEN", true);
    assert!([STOP, TAKE].iter().all(|id| e.store().order(id).is_some()));
    e.drain_actions().for_each(drop);
    e
}
fn cancel(e: &mut TestEngine, ids: &[&str], anyway: bool) -> Vec<Action> {
    let ids = ids.iter().map(|id| (*id).to_owned()).collect();
    let command = 99;
    let cancel = match anyway {
        true => Command::CancelOrdersWithoutStop { command, ids },
        false => Command::CancelOrders { command, ids },
    };
    e.handle(NOW + 10.0, Event::Command(cancel));
    actions(e)
}
fn sent(out: &[Action]) -> Vec<HttpRequest> {
    let mut sent = http(out.to_vec());
    sent.retain(|request| request.url.ends_with("/v3/delete-order"));
    sent
}
#[test]
fn only_the_stop_or_the_take_profit_cancels_nothing_and_names_what_would_go() {
    let order = "your BTCUSDT buy order at 60000";
    for (ids, filled, texts) in [
        (
            &[STOP][..],
            0.0,
            [
                "This stop loss was not",
                order,
                "its take profit at 65000",
                "cancels all of them",
            ],
        ),
        (
            &[TAKE][..],
            0.0,
            [
                "This take profit was not",
                order,
                "its stop loss at 50000",
                "cancels all of them",
            ],
        ),
        (
            &[STOP, TAKE][..],
            0.0,
            [
                "Nothing was cancelled",
                order,
                "and cancelling one",
                "cancels all of them",
            ],
        ),
        (
            &[STOP][..],
            4.0,
            [
                "was not cancelled",
                order,
                "4 BTC of it has filled",
                "would get no new stop",
            ],
        ),
        (
            &[TAKE][..],
            4.0,
            [
                "was not cancelled",
                order,
                "4 BTC of it has filled",
                "would get a stop of its own first",
            ],
        ),
    ] {
        let mut e = waiting(filled);
        let out = cancel(&mut e, ids, false);
        assert!(sent(&out).is_empty(), "{ids:?}");
        let error = failure_of(&out);
        for text in texts.iter().chain([&CANCEL_LINKED]) {
            assert!(error.message.contains(text), "{text}: {}", error.message);
        }
        assert_eq!(error.message.contains("has filled"), filled > 0.0);
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(error.kind, Some(ErrorKind::Unsupported));
        for id in ["parent", STOP, TAKE] {
            assert!(e.store().order(id).is_some(), "{id}");
        }
    }
}

#[test]
fn a_leg_among_other_orders_keeps_them_all() {
    let mut e = waiting(0.0);
    let out = cancel(&mut e, &["other", STOP], false);
    assert!(sent(&out).is_empty());
    assert!(
        failure_of(&out)
            .message
            .starts_with("Nothing was cancelled.")
    );
}

/// "Cancel anyway" would end every one of them, so every one is named.
#[test]
fn legs_of_two_orders_name_both() {
    let mut e = waiting(0.0);
    let mut second = e.store().order("parent").unwrap().clone();
    (second.id, second.price) = ("second".into(), 59000.0);
    e.store_mut().upsert_order(second);
    let out = cancel(&mut e, &[STOP, "second__stop_loss"], false);
    assert!(sent(&out).is_empty());
    let message = failure_of(&out).message;
    for text in [
        "buy order at 60000",
        "The same goes for your BTCUSDT buy order at 59000",
    ] {
        assert!(message.contains(text), "{message}");
    }
}

#[test]
fn a_leg_whose_order_is_not_known_is_not_sent_either() {
    let mut e = ready();
    let out = cancel(&mut e, &["abc__stop_loss"], false);
    assert!(sent(&out).is_empty());
    let message = failure_of(&out).message;
    assert!(message.contains("in one order with its entry") && message.contains(CANCEL_LINKED));
}

#[test]
fn cancel_anyway_ends_the_order_and_says_so() {
    for (filled, told) in [(0.0, false), (4.0, true)] {
        let mut e = waiting(filled);
        let out = cancel(&mut e, &[STOP], true);
        let sent = sent(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(form(&sent[0])["id"], "parent");
        assert!(
            warnings(&out).is_empty(),
            "nothing is told before ApeX took it"
        );
        response(&mut e, &sent[0], NOW + 20.0, REAL_CANCEL);
        let out = actions(&mut e);
        assert!(done(&out, 99));
        let [warning] = &warnings(&out)[..] else {
            panic!("one warning");
        };
        assert!(warning.contains("your BTCUSDT buy order at 60000: the stop loss you cancelled"));
        assert_eq!(
            warning.contains("4 BTC of it had filled"),
            told,
            "{warning}"
        );
        for id in ["parent", STOP, TAKE] {
            assert!(e.store().order(id).is_none(), "{id}");
        }
    }
}

#[test]
fn a_refused_cancel_anyway_claims_nothing_ended() {
    let mut e = waiting(0.0);
    let out = cancel(&mut e, &[STOP], true);
    response(&mut e, &sent(&out)[0], NOW + 20.0, REFUSED);
    let out = actions(&mut e);
    assert!(warnings(&out).is_empty());
    failure_of(&out);
}

#[test]
fn the_order_itself_is_cancelled_as_before() {
    for ids in [&["parent"][..], &["parent", STOP], &["parent", STOP, TAKE]] {
        let mut e = waiting(0.0);
        let out = cancel(&mut e, ids, false);
        let sent = sent(&out);
        assert_eq!(form(&sent[0])["id"], "parent", "{ids:?}");
        response(&mut e, &sent[0], NOW + 20.0, REAL_CANCEL);
        assert!(warnings(&actions(&mut e)).is_empty(), "{ids:?}");
    }
}
