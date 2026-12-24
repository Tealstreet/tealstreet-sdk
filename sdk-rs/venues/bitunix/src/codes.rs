//! Native Bitunix codes; the engine owns error precedence and retry evidence.
use safe_cex_engine::{
    ErrorKind, Response,
    classify::{
        self, CodeTable, Intent, Key, Native, NativeCode, ReadFailure, Released, Row,
        SatisfiedIntent, Verdict,
    },
};
use serde::Deserialize;
use std::borrow::Cow;

const fn row(code: Key, verdict: Verdict) -> Row {
    Row {
        key: code,
        verdict,
        only: None,
    }
}
const ROWS: [Row; 21] = [
    // 30018: Reduce-only order failed: no position opened.
    // https://www.bitunix.com/api-docs/futures/ErrorCode/error_code.html
    Row {
        key: Key::Int(30018),
        verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
        only: None,
    },
    // 30004: Position does not exist.
    // https://www.bitunix.com/api-docs/futures/ErrorCode/error_code.html
    Row {
        key: Key::Int(30004),
        verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
        only: None,
    },
    row(Key::Int(403), Verdict::Refused(ErrorKind::AuthPermission)),
    row(Key::Int(10004), Verdict::Refused(ErrorKind::AuthPermission)),
    row(Key::Int(10003), Verdict::Refused(ErrorKind::AuthInvalid)),
    // "Sign signature error": a write re-signs once with a fresh nonce.
    row(
        Key::Int(10007),
        Verdict::RefusedResend(ErrorKind::AuthInvalid),
    ),
    Row {
        key: Key::Int(10007),
        verdict: Verdict::Refused(ErrorKind::AuthInvalid),
        only: Some(Intent::Read),
    },
    row(Key::Int(10005), Verdict::Refused(ErrorKind::RateLimited)),
    row(Key::Int(10006), Verdict::Refused(ErrorKind::RateLimited)),
    row(Key::Int(10001), Verdict::Unknown(Some(ErrorKind::Network))),
    row(Key::Int(10002), Verdict::Refused(ErrorKind::InvalidInput)),
    row(Key::Int(10008), Verdict::Refused(ErrorKind::InvalidInput)),
    row(Key::Int(10010), Verdict::Refused(ErrorKind::InvalidInput)),
    row(Key::Int(10011), Verdict::Refused(ErrorKind::InvalidInput)),
    row(Key::Int(10009), Verdict::Refused(ErrorKind::Rejected)),
    row(
        Key::Range(20001, 20016),
        Verdict::Refused(ErrorKind::Rejected),
    ),
    row(
        Key::Range(30001, 30041),
        Verdict::Refused(ErrorKind::Rejected),
    ),
    row(
        Key::Range(200001, 200099),
        Verdict::Refused(ErrorKind::Rejected),
    ),
    row(
        Key::Range(300001, 300099),
        Verdict::Refused(ErrorKind::Rejected),
    ),
    row(
        Key::Range(500001, 500099),
        Verdict::Refused(ErrorKind::Rejected),
    ),
    row(
        Key::Range(40001, 40008),
        Verdict::Refused(ErrorKind::Rejected),
    ),
];
pub(crate) const BITUNIX: CodeTable = CodeTable {
    rows: &ROWS,
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
    // Native `response_data`: these statuses refuse a write before execution.
    status: &[
        (400, Verdict::Refused(ErrorKind::Rejected)),
        (401, Verdict::Refused(ErrorKind::AuthInvalid)),
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};
/// `BITUNIX` for a cancel with nothing to place after it: 20007 (order not found, filled or
/// canceled) is then what the cancel asked for. A rebuild keeps it a refusal.
pub(crate) const BITUNIX_CANCEL: CodeTable = CodeTable {
    rows: &CANCEL_ROWS,
    ..BITUNIX
};
pub(crate) const NOT_FOUND: i64 = 20007;
const CANCEL_ROWS: [Row; ROWS.len() + 1] = {
    let mut rows = [Row {
        key: Key::Int(NOT_FOUND),
        verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
        only: Some(Intent::Cancel),
    }; ROWS.len() + 1];
    let mut index = 0;
    while index < ROWS.len() {
        rows[index + 1] = ROWS[index];
        index += 1;
    }
    rows
};
#[derive(Deserialize)]
struct Evidence<'a> {
    #[serde(default, borrow)]
    code: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow, deserialize_with = "crate::wire::text")]
    msg: Cow<'a, str>,
    #[serde(default, borrow)]
    data: Option<&'a serde_json::value::RawValue>,
}
pub(crate) fn seed_success(response: &Response<'_>) -> bool {
    (200..300).contains(&response.status)
        && serde_json::from_str::<Evidence<'_>>(response.body).is_ok_and(|e| {
            e.code
                .and_then(|c| serde_json::from_str::<crate::error::Code>(c.get()).ok())
                .is_some_and(|c| c.0 == 0)
                && e.data.is_some()
        })
}
pub(crate) fn read_failure(response: &Response<'_>, fallback: &str) -> ReadFailure {
    let parsed = serde_json::from_str::<Evidence<'_>>(response.body).ok();
    let native = parsed.as_ref().and_then(|e| {
        e.code
            .and_then(|c| classify::decode_int(c.get()))
            .filter(|code| *code != 0)
            .map(|c| Native {
                code: NativeCode::Int(c),
                message: &e.msg,
            })
    });
    let message = native
        .as_ref()
        .filter(|native| !native.message.is_empty())
        .map(|native| native.message.to_owned())
        .unwrap_or_else(|| {
            if (200..300).contains(&response.status) {
                fallback.into()
            } else {
                format!("Bitunix HTTP {}", response.status)
            }
        });
    classify::read(
        &BITUNIX,
        Released::Response(response),
        native.as_ref(),
        message,
    )
}
#[cfg(test)]
mod tests {
    #[test]
    fn shared_native_table_is_valid() {
        safe_cex_engine::classify::assert_table(&super::BITUNIX);
        safe_cex_engine::classify::assert_table(&super::BITUNIX_CANCEL);
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn typed_refusals_keep_unknown_statuses_and_codes_untyped() {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        for (code, cause) in [
            (30004, "REDUCE_ONLY_NO_POSITION"),
            (30018, "REDUCE_ONLY_NO_POSITION"),
        ] {
            let native = Native {
                code: NativeCode::Int(code),
                message: "localized native text",
            };
            for status in [200, 400, 408, 429, 500, 503] {
                let response = safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: "",
                };
                let fact = classify::fact(
                    &BITUNIX,
                    Intent::Place,
                    Released::Response(&response),
                    Some(&native),
                    "unchanged text",
                );
                let wire = serde_json::to_value(fact.error()).unwrap();
                if matches!(status, 200 | 400) {
                    assert_eq!(wire["causeCode"], cause, "code {code}");
                    assert_eq!(wire["kind"], "rejected");
                    assert_eq!(wire["outcome"], "rejected");
                } else {
                    assert!(wire.get("causeCode").is_none());
                    assert_eq!(wire["outcome"], "unknown");
                }
                assert_eq!(wire["message"], "unchanged text");
            }
        }
        let native = Native {
            code: NativeCode::Int(99999999),
            message: "No position Post Only",
        };
        let response = safe_cex_engine::Response {
            status: 200,
            headers: "",
            body: "",
        };
        assert!(
            classify::fact(
                &BITUNIX,
                Intent::Place,
                Released::Response(&response),
                Some(&native),
                "native"
            )
            .error()
            .cause_code
            .is_none()
        );
    }
}
