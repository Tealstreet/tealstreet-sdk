//! TEAL-240: Bitrue futures has no order modify and publishes no limit-price
//! band, so a limit amend stays cancel-then-place. A documented placement
//! refusal of the replacement proves the order is gone and is reported as such;
//! an unclear answer stays Unknown. Neither is ever resent.
mod support;
use safe_cex_engine::{ErrorKind, HttpRequest, Method, Notice, Outcome, VenueError};
use support::trading::*;

const DECLINED: &str = "Your E-BTC-USDT order was cancelled and its replacement was declined";
const UNCONFIRMED: &str = "Your E-BTC-USDT order was cancelled, but its replacement wasn’t confirmed. Check your open orders before trying again.";

fn failure(h: &Harness) -> VenueError {
    h.notices
        .iter()
        .find_map(|n| match n {
            Notice::CommandFailed { command: 7, error } => Some(error.clone()),
            _ => None,
        })
        .expect("a failure")
}
fn order_posts(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|r| r.method == Method::Post && r.url.ends_with("/fapi/v2/order"))
        .count()
}
/// A resting limit amended to 1990: read, cancel, proven cancel, then the replacement.
fn replacement() -> (Harness, HttpRequest) {
    let mut h = Harness::new();
    h.order(0.);
    h.amend();
    let inspect = h.take(Method::Get, "/fapi/v2/order?");
    h.reply(inspect, &detail("INIT", 0., ""));
    let cancel = h.take(Method::Post, "/fapi/v2/cancel");
    h.reply(
        cancel,
        r#"{"code":"0","data":{"orderId":"2334151155877155281"}}"#,
    );
    let verify = h.take(Method::Get, "/fapi/v2/order?");
    h.reply(verify, &detail("CANCELED", 0., ""));
    let create = h.take(Method::Post, "/fapi/v2/order");
    assert_eq!(body(&create)["price"], 1990.0);
    (h, create)
}

#[test]
fn a_replacement_refused_for_its_price_says_the_order_was_cancelled_and_declined() {
    // -1155 "Order price deviates significantly from the latest trade price",
    // -1138 "Order price is out of allowable range": Bitrue's unpublished band.
    for (status, code) in [(400, -1155), (200, -1155), (200, -1138)] {
        let (mut h, create) = replacement();
        h.reply_status(
            create,
            status,
            &format!(r#"{{"code":"{code}","msg":"price refused","data":null}}"#),
        );
        let error = failure(&h);
        assert_eq!(error.kind, Some(ErrorKind::Rejected), "{code}: {error:?}");
        assert_eq!(
            error.outcome, None,
            "{code}: the cancel landed, so not wholly Rejected"
        );
        assert!(error.message.contains(DECLINED), "{code}: {error:?}");
        assert!(!error.message.contains("confirm"), "{code}: {error:?}");
        assert_eq!(error.venue_code.as_deref(), Some(&*code.to_string()));
        assert_eq!(order_posts(&h), 0, "{code}: a refusal is never resent");
    }
}

#[test]
fn a_replacement_refused_for_its_size_or_precision_is_also_declined() {
    for code in [-1111, -1136, -1150, -2017] {
        let (mut h, create) = replacement();
        h.reply(create, &format!(r#"{{"code":"{code}","msg":"refused"}}"#));
        let error = failure(&h);
        assert_eq!(error.kind, Some(ErrorKind::Rejected), "{code}: {error:?}");
        assert_eq!(
            error.outcome, None,
            "{code}: the cancel landed, so not wholly Rejected"
        );
        assert!(error.message.contains(DECLINED), "{code}: {error:?}");
        assert_eq!(order_posts(&h), 0);
    }
}

#[test]
fn an_unclear_replacement_answer_stays_unknown_and_is_never_resent() {
    for (status, body) in [
        (200, r#"{"code":"-5999","msg":"unlisted"}"#),
        (200, r#"{"code":"-1003","msg":"too frequent"}"#),
        (200, r#"{"code":"-1007","msg":"backend timeout"}"#),
        (429, r#"{"code":"-1155","msg":"rate"}"#),
        (503, r#"{"code":"-1155","msg":"unavailable"}"#),
        // A refusal code beside order data does not prove nothing rests.
        (
            200,
            r#"{"code":"-1155","msg":"refused","data":{"orderId":9}}"#,
        ),
    ] {
        let (mut h, create) = replacement();
        h.reply_status(create, status, body);
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{body}: {error:?}");
        assert!(!error.message.contains(DECLINED), "{body}: {error:?}");
        assert_eq!(order_posts(&h), 0, "{body}: never resent");
        if !matches!(status, 429 | 503) {
            assert!(error.message.contains(UNCONFIRMED), "{body}: {error:?}");
        }
    }
}

#[test]
fn a_new_order_keeps_its_ordinary_classification() {
    // The replacement table applies to an amend's replacement only.
    let mut h = Harness::new();
    h.place(r#"[{"symbol":"E-BTC-USDT","type":"limit","side":"buy","amount":0.01,"price":2000}]"#);
    let create = h.take(Method::Post, "/fapi/v2/order");
    h.reply(create, r#"{"code":"-1155","msg":"price refused"}"#);
    assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
    assert_eq!(order_posts(&h), 0);
}
