//! A plain cancel Hyperliquid answers "Order was never placed, already canceled, or filled"
//! proves only that the order is no longer open. The order's final status decides the
//! result: cancelled resolves, filled rejects `ORDER_GONE` with the amount, and no answer
//! inside the bound is Unknown. A caller never reads "cancelled" for a filled order, so a
//! script that cancels then places again does not double its size (TEAL-1262).
use super::*;
use safe_cex_engine::Outcome;
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::write_plan::ElementResult;

pub(super) const GONE: &str = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}"#;

pub(super) fn outcome(
    actions: &[Action],
    command: u32,
) -> Option<Result<(), &safe_cex_engine::VenueError>> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: id, .. }) if *id == command => Some(Ok(())),
        Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
            Some(Err(error))
        }
        _ => None,
    })
}

pub(super) fn status_read(actions: &[Action]) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if !r.url.ends_with("/exchange") && kind(r) == "orderStatus" => {
            Some(r.clone())
        }
        _ => None,
    })
}

/// A ready engine whose resting buy 9 (size 1) HL then calls already gone on cancel.
/// Returns the final-status read the cancel holds for, with the actions so far.
fn cancel_gone() -> (Engine<Hyperliquid>, HttpRequest, Vec<Action>) {
    let (mut e, socket) = ready("disabled");
    open_order(&mut e, socket, 1900.0);
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["9".into()],
        }),
    );
    let cancel = write(&mut e);
    reply_at(&mut e, &cancel, 2001.0, GONE);
    let actions = fire_timers(&mut e);
    assert!(
        outcome(&actions, 7).is_none(),
        "held for the status: {actions:?}"
    );
    let read = status_read(&actions).expect("the order's final status is read");
    assert_eq!(body(&read)["oid"], 9);
    assert!(e.store().order("9").is_none(), "HL proved it is not open");
    (e, read, actions)
}

#[test]
fn an_order_that_filled_just_before_the_cancel_rejects_with_the_fill() {
    let (mut e, read, _) = cancel_gone();
    answer_final(&mut e, &read, "filled", 1., 0.);
    let actions = fire_timers(&mut e);
    let error = outcome(&actions, 7)
        .expect("the cancel ends")
        .expect_err("a filled order is never reported cancelled");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
    assert!(
        error.message.contains("already filled (1 of 1)"),
        "{}",
        error.message
    );
    let rows = error.elements.as_deref().expect("its row");
    assert!(
        matches!(&rows[0].result, ElementResult::NotSent { error: Some(row) }
            if row.cause_code == Some(ErrorCause::OrderGone)),
        "{rows:?}"
    );
}

/// A trigger order that fired is gone too, but nothing proves what its execution filled.
#[test]
fn a_triggered_order_is_unknown_and_never_said_to_have_filled() {
    let (mut e, read, _) = cancel_gone();
    answer_final(&mut e, &read, "triggered", 1., 1.);
    let actions = fire_timers(&mut e);
    let error = outcome(&actions, 7).unwrap().unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        error.message.contains("had already triggered")
            && error.message.contains("Check your fills")
            && !error.message.contains("already filled"),
        "{}",
        error.message
    );
}

/// `filled` proves the fill; sizes that do not add up are left out, never guessed.
#[test]
fn a_filled_status_with_an_open_size_names_no_amount() {
    let (mut e, read, _) = cancel_gone();
    answer_final(&mut e, &read, "filled", 1., 0.4);
    let actions = fire_timers(&mut e);
    let error = outcome(&actions, 7).unwrap().unwrap_err();
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
    assert!(
        error
            .message
            .contains("had already filled before the cancel"),
        "{}",
        error.message
    );
}

/// Two orders in one command, 9 and 10: each row says what became of its own order, and
/// only a command that cancelled nothing is a plain refusal.
#[test]
fn each_order_of_a_batch_keeps_its_own_result() {
    const MISS: &str =
        r#"{"error":"Order was never placed, already canceled, or filled. asset=0"}"#;
    // (row 9's answer, 9's status, 10's status, whole outcome, whole cause)
    let gone = Some(ErrorCause::OrderGone);
    for (first, nine, ten, whole, cause) in [
        (r#""success""#, "", "filled", Outcome::Unknown, None),
        (MISS, "canceled", "filled", Outcome::Unknown, None),
        (MISS, "filled", "filled", Outcome::Rejected, gone),
        (MISS, "filled", "triggered", Outcome::Unknown, None),
    ] {
        let (mut e, socket) = ready("disabled");
        open_order(&mut e, socket, 1900.0);
        message(
            &mut e,
            socket,
            1901.0,
            r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":10,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"},"status":"open"}]}"#,
        );
        e.drain_plain().for_each(drop);
        e.handle(
            2000.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["9".into(), "10".into()],
            }),
        );
        let cancel = write(&mut e);
        reply_at(
            &mut e,
            &cancel,
            2001.0,
            &format!(
                r#"{{"status":"ok","response":{{"type":"cancel","data":{{"statuses":[{first},{MISS}]}}}}}}"#
            ),
        );
        let mut actions = fire_timers(&mut e);
        for _ in 0..2 {
            if let Some(read) = status_read(&actions) {
                let status = if body(&read)["oid"] == 9 { nine } else { ten };
                let open = if status == "filled" { 0. } else { 1. };
                actions.retain(|a| !matches!(a, Action::Http(r) if r.id == read.id));
                assert!(outcome(&actions, 7).is_none(), "{actions:?}");
                answer_final(&mut e, &read, status, 1., open);
                actions.extend(fire_timers(&mut e));
            }
        }
        if outcome(&actions, 7).is_none() {
            actions = support::answer_open_orders(&mut e, &actions, &[]);
        }
        let error = outcome(&actions, 7).expect("ends").unwrap_err();
        assert_eq!(error.outcome, Some(whole), "{nine}/{ten}: {error:?}");
        assert_eq!(error.cause_code, cause, "{nine}/{ten}");
        let rows = error.elements.as_deref().expect("rows");
        for (row, status) in rows.iter().zip([nine, ten]) {
            assert!(
                match status {
                    "filled" => matches!(row.result, ElementResult::NotSent { .. }),
                    "triggered" => matches!(row.result, ElementResult::Unknown { .. }),
                    _ => matches!(row.result, ElementResult::Applied { .. }),
                },
                "{nine}/{ten}: {rows:?}"
            );
        }
    }
}

/// A repeated cancel, or one racing another tab's, ended without a fill: it stays harmless.
/// A part filled before an earlier cancel still reads cancelled, as any cancel does.
#[test]
fn an_order_already_cancelled_resolves_quietly() {
    for open in [1., 0.4] {
        let (mut e, read, _) = cancel_gone();
        answer_final(&mut e, &read, "canceled", 1., open);
        let actions = fire_timers(&mut e);
        let actions = support::answer_open_orders(&mut e, &actions, &[]);
        assert!(
            matches!(outcome(&actions, 7), Some(Ok(()))),
            "{open}: {actions:?}"
        );
    }
}

/// No answer inside the bound: neither cancelled nor filled is claimed.
#[test]
fn an_unread_final_status_is_unknown_and_says_to_check_fills() {
    let (mut e, read, actions) = cancel_gone();
    let until = safe_cex_engine::test_support::dispatch_now(&e) + 6_000.0;
    let actions = support::advance_packet_timers(&mut e, actions, until);
    let error = outcome(&actions, 7).unwrap().unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("your fills"), "{}", error.message);
    // An edit may have given it another order ID, so nothing reads it as ended (TEAL-1596).
    assert!(
        error.message.contains("may still be open") && !error.message.contains("already"),
        "{}",
        error.message
    );
    // A late answer changes nothing.
    answer_final(&mut e, &read, "filled", 1., 0.);
    assert!(outcome(&fire_timers(&mut e), 7).is_none());
}

/// A status still saying open (the cancel and the read raced) is asked again in the bound.
#[test]
fn a_status_still_open_is_read_again() {
    // An open status would otherwise be followed by an amend's listing read.
    answer_listing_by_hand();
    answer_final_by_hand();
    let (mut e, read, _) = cancel_gone();
    answer_final(&mut e, &read, "open", 1., 1.);
    let actions = fire_timers(&mut e);
    let again = status_read(&actions).expect("asked again");
    answer_final(&mut e, &again, "filled", 1., 0.);
    let actions = fire_timers(&mut e);
    let error = outcome(&actions, 7).unwrap().unwrap_err();
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
}

/// The script shape the ticket names: cancel, and place again only once the cancel
/// resolves. An order that filled first fails the cancel, so nothing is placed twice.
#[test]
fn a_script_that_cancels_then_places_does_not_double_a_filled_order() {
    let (mut e, read, _) = cancel_gone();
    answer_final(&mut e, &read, "filled", 1., 0.);
    let mut actions = fire_timers(&mut e);
    if matches!(outcome(&actions, 7), Some(Ok(()))) {
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 8,
                orders: vec![opts(
                    r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
                )],
            }),
        );
        actions.extend(fire_timers(&mut e));
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "nothing placed again: {actions:?}"
    );
}
