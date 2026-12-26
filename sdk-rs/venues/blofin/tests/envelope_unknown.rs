// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[allow(dead_code)]
mod support;

use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome};
use serde_json::json;
use support::*;

fn answer(envelope: &str) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.requests.clear();
    let orders = (0..21)
        .map(|index| json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":format!("caller{index}")}))
        .collect::<Vec<_>>();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(json!(orders)).unwrap(),
        }),
    );
    h.collect();
    let rows = (0..20)
        .map(|index| {
            json!({"orderId":(100+index).to_string(),"code":if index==19 {"102014"} else {"0"},"msg":if index==19 {"refused"} else {"success"}})
        })
        .collect::<Vec<_>>();
    h.reply_batch(&json!({"code":envelope,"msg":"envelope diagnostic","data":rows}).to_string());
    h
}

#[test]
fn unknown_envelopes_keep_the_journal_and_emit_outcome_unknown_once() {
    for envelope in ["103013", "999999", "", "429"] {
        let h = answer(envelope);
        let error = h.failures.last().expect("uncertain batch failed");
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        // BloFin's own text and code are in the message and its fields (TEAL-1221).
        let cause = if envelope.is_empty() {
            "envelope diagnostic".to_owned()
        } else {
            format!("envelope diagnostic ({envelope})")
        };
        let text = format!(
            "We couldn’t confirm this change: {cause}. Check your open orders before trying again."
        );
        assert_eq!(error.message, text);
        assert_eq!(error.venue_code.as_deref().unwrap_or_default(), envelope);
        assert_eq!(error.venue_message.as_deref(), Some("envelope diagnostic"));
        assert!(
            error
                .partial
                .as_ref()
                .is_none_or(|partial| partial.order_ids.is_empty())
        );
        let rows = error.elements.as_ref().expect("full logical journal");
        assert_eq!(rows.len(), 21);
        assert!(rows[..20].iter().all(
            |row| matches!(&row.result, ElementResult::Unknown { error }
            if error.message == text
                && error.venue_code.as_deref().unwrap_or_default() == envelope
                && error.venue_message.as_deref() == Some("envelope diagnostic"))
        ));
        assert!(matches!(
            rows[20].result,
            ElementResult::NotSent { error: None }
        ));
        assert!(
            h.e.store().order("100").is_none(),
            "no row effects under an unknown envelope"
        );
        let events = h
            .actions
            .iter()
            .filter(|action| {
                matches!(action,
                    Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"
                        && event.message == "We couldn’t confirm this change. Check your open orders before trying again."
                && event.fields.iter().any(|(key, value)| *key == "outcome" && value.as_str() == Some("unknown"))
                )
            })
            .count();
        assert_eq!(events, 1, "one outcome event for {envelope}");
        assert_eq!(
            h.requests
                .iter()
                .filter(|(method, _)| *method == Method::Post)
                .count(),
            1
        );
    }
}

#[test]
fn success_and_aggregate_envelopes_keep_their_row_facts() {
    for envelope in ["0", "1", "2", "102014"] {
        let h = answer(envelope);
        let error = h.failures.last().expect("native refusal stops this batch");
        assert_ne!(error.outcome, Some(Outcome::Unknown));
        let rows = error.elements.as_ref().expect("full logical journal");
        assert!(
            rows[..19]
                .iter()
                .all(|row| matches!(row.result, ElementResult::Placed { .. }))
        );
        assert!(
            matches!(&rows[19].result, ElementResult::NotSent { error: Some(error) }
            if error.outcome == Some(Outcome::Rejected))
        );
        assert!(matches!(
            rows[20].result,
            ElementResult::NotSent { error: None }
        ));
        assert_eq!(error.partial.as_ref().unwrap().order_ids.len(), 19);
        assert!(!h.actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"
        )));
    }
}

/// TEAL-1216, captured live 2026-12-26: BloFin refused all eight legs of a scaled order, and
/// the trader was told they were not confirmed. Its reason must reach every leg.
#[test]
fn a_ladder_refused_whole_reports_the_venue_reason_on_every_leg() {
    const SHAPE: &str =
        "attachAlgoOrders cannot be used together with take-profit/stop-loss parameters";
    const LIMIT: &str = "Order failed. The maximum available position amount is 90 coins under current leverage 150x";
    for (code, reason) in [("152612", SHAPE), ("102087", LIMIT)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.requests.clear();
        let leg = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000});
        h.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 7,
                orders: serde_json::from_value(json!(vec![leg; 8])).unwrap(),
            }),
        );
        h.collect();
        if code == "152612" {
            h.reply(
                "batch-orders",
                &json!({"code":code,"msg":reason}).to_string(),
            );
        } else {
            let rows = vec![json!({"orderId":"0","msg":reason,"code":code,"positionId":""}); 8];
            h.reply_batch(
                &json!({"code":"1","msg":"All operations failed","data":rows}).to_string(),
            );
        }
        let error = h.failures.last().expect("the ladder was refused");
        assert_ne!(error.outcome, Some(Outcome::Unknown), "{code}");
        assert!(error.message.contains(reason), "{}", error.message);
        let legs = error.elements.as_ref().expect("every leg is answered");
        assert_eq!(legs.len(), 8);
        for leg in legs.iter() {
            assert!(
                matches!(&leg.result, ElementResult::NotSent { error: Some(error) }
                    if error.venue_code.as_deref() == Some(code) && error.message.contains(reason)),
                "{leg:?}"
            );
        }
    }
}
