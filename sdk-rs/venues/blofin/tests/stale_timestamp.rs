//! BloFin answers 152405 to a request whose `ACCESS-TIMESTAMP` is more than 60 s
//! behind its clock, before processing it: typically a read signed before the
//! device slept and delivered after it woke (TEALSTREET-NEXT-E6R).
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, ErrorKind, Event, Notice, Outcome};
use support::*;

const STALE: &str = r#"{"code":"152405","msg":"Timestamp in header or signature has expired, need to be within 60s"}"#;

fn stamp(request: &safe_cex_engine::HttpRequest) -> f64 {
    request
        .headers
        .iter()
        .find(|(name, _)| *name == "ACCESS-TIMESTAMP")
        .and_then(|(_, value)| value.parse().ok())
        .expect("signed read")
}

fn failed_reads(h: &Harness) -> Vec<&str> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "request.failed" => {
                Some(event.message.as_str())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_stale_signature_on_an_orders_read_says_so_and_the_retry_is_signed_afresh() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.actions.clear();
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    let refused = h.take("orders-pending");
    let first = stamp(&refused);
    h.respond_at(refused, STALE, 10_000.0);

    let [message] = failed_reads(&h)[..] else {
        panic!("one failed-read notice: {:?}", failed_reads(&h));
    };
    assert!(!message.contains("expected list"), "{message}");
    assert!(message.contains("152405"), "{message}");
    assert!(
        message.contains("more than 60 seconds after it was signed"),
        "{message}"
    );

    let retry = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 11_000.0 => Some(*timer),
            _ => None,
        })
        .expect("orders read retry");
    h.handle(11_000.0, Event::TimerFired { timer: retry });
    h.collect();
    let resent = h.take("orders-pending");
    assert!(
        stamp(&resent) >= first + 1_000.0,
        "the retry carries a fresh stamp, not the refused one"
    );
}

#[test]
fn a_stale_signature_on_a_placement_is_a_known_refusal() {
    for body in [STALE.to_owned(), STALE.replace("}", r#","data":[]}"#)] {
        let mut h = Harness::new();
        h.seed();
        let orders: Vec<PlaceOrderOpts> = serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":50000}]"#,
        )
        .unwrap();
        h.handle(
            1.0,
            Event::Command(Command::PlaceOrders { command: 7, orders }),
        );
        h.collect();
        let request = h.take("batch-orders");
        h.respond(request, &body);
        let [error] = h.failures.as_slice() else {
            panic!("{body}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{body}");
        assert_eq!(error.kind, Some(ErrorKind::Rejected), "{body}");
        assert_eq!(error.venue_code.as_deref(), Some("152405"), "{body}");
        assert!(
            !error.legacy_text().contains("confirm"),
            "{body}: {}",
            error.legacy_text()
        );
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get),
            "{body}: a refused placement is never resent"
        );
    }
}
