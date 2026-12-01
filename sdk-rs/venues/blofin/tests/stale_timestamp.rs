//! BloFin answers 152405 to a request whose `ACCESS-TIMESTAMP` is more than 60 s
//! behind its clock, before processing it: typically a read signed before the
//! device slept and delivered after it woke (TEALSTREET-NEXT-E6R).
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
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

/// 152405 refuses only the copy that arrived late. A host resend after sleep can
/// follow an earlier delivery that placed the order, so the write stays Unknown.
#[test]
fn a_stale_signature_on_a_placement_stays_unknown_and_is_never_resent() {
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
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{body}");
        assert_eq!(error.venue_code.as_deref(), Some("152405"), "{body}");
        assert_eq!(
            error.legacy_text(),
            "We couldn’t confirm this change: the request reached BloFin more than 60 seconds after it was signed (152405). Check your open orders before trying again.",
            "{body}"
        );
        let urls: Vec<_> = h.pending.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://openapi.blofin.com/api/v1/trade/orders-pending?limit=100"],
            "{body}: only the reconcile snapshot follows; the placement is never resent"
        );
    }
}
