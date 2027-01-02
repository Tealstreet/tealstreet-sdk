//! Why a write went unconfirmed, in the exchange's own words (TEAL-1221). Presentation only:
//! nothing here reads proof from the words or changes an outcome.
use crate::error::{split_action, with_detail};
use crate::write_plan::ElementResult;
use crate::{ErrorKind, Outcome, VenueError};
use serde::Deserialize;
use serde_json::value::RawValue;

/// How our sentences about an unconfirmed change end when they give no reason yet.
/// "We couldn’t confirm this order" stays out: NX matches that text exactly.
const UNEXPLAINED: [&str; 3] = [
    "confirm this change",
    "confirm this leverage change",
    "confirm this position mode change",
];

/// Adds the exchange's own text and code to an Unknown failure that gives no reason.
pub(crate) fn name(error: &mut VenueError) {
    if error.outcome != Some(Outcome::Unknown) {
        return;
    }
    let (body, _) = split_action(&error.message);
    let body = body.trim_end_matches('.');
    if !UNEXPLAINED.iter().any(|end| body.ends_with(end)) || says(error) {
        return;
    }
    let cause = if own_facts(error) { cause(error) } else { None };
    let rows = error.elements.as_deref();
    let cause = cause.or_else(|| {
        rows?.iter().find_map(|row| match &row.result {
            ElementResult::Unknown { error } => self::cause(error),
            _ => None,
        })
    });
    if let Some(cause) = cause {
        error.message = with_detail(&error.message, &cause);
    }
}

/// Some venues put the exchange's words before our sentence: "OKX 50026: busy. We couldn’t …".
fn says(error: &VenueError) -> bool {
    [error.venue_message.as_deref(), error.venue_code.as_deref()]
        .into_iter()
        .flatten()
        .map(|fact| fact.trim().trim_end_matches('.'))
        .any(|fact| !fact.is_empty() && !ours(fact) && error.message.contains(fact))
}

fn ours(text: &str) -> bool {
    UNEXPLAINED.iter().any(|end| text.contains(end))
}

/// A definite refusal of another order is not why this one is unconfirmed.
fn own_facts(error: &VenueError) -> bool {
    !matches!(
        error.kind,
        Some(ErrorKind::Rejected | ErrorKind::InvalidInput | ErrorKind::InsufficientBalance)
    ) && !error.elements.as_deref().is_some_and(|rows| {
        rows.iter().any(|row| {
            matches!(&row.result, ElementResult::NotSent { error: Some(refused) }
                if refused.venue_code == error.venue_code
                    && refused.venue_message == error.venue_message)
        })
    })
}

fn cause(error: &VenueError) -> Option<String> {
    let code = error.venue_code.as_deref();
    if code.is_some_and(success) {
        return None;
    }
    let code = code.filter(|code| code_shaped(code));
    // Without a reply the kept text is ours or the connection's, and says nothing to a trader.
    let replied = code.is_some()
        || !matches!(
            error.kind,
            None | Some(ErrorKind::Internal | ErrorKind::Network | ErrorKind::Timeout)
        );
    let text = error.venue_message.as_deref().filter(|_| replied);
    let Some(text) = text.and_then(readable) else {
        return code.map(|code| format!("exchange code {code}"));
    };
    // NX reads this exact form, so the quoted words hold no quote themselves.
    let said = format!("the exchange said \"{}\"", text.replace('"', "'"));
    Some(match code {
        Some(code) if !said.contains(code) => format!("{said} ({code})"),
        _ => said,
    })
}

/// A venue's text without our own "Orderly HTTP 429: " before it.
fn without_status(text: &str) -> &str {
    let reply = text.split_once(" HTTP ").and_then(|(_, rest)| {
        let (status, reply) = rest.split_once(": ")?;
        (status.len() == 3 && status.bytes().all(|byte| byte.is_ascii_digit())).then_some(reply)
    });
    reply.unwrap_or(text)
}

/// The exchange's text as one clean line, or nothing when it is a page, a body or a sentence
/// of ours that says no more.
fn readable(text: &str) -> Option<String> {
    let text = without_status(split_action(text).0.trim());
    let text = text.trim_end_matches('.');
    if text.contains(['{', '<']) || ours(text) {
        return None;
    }
    let text = crate::diagnostic::venue_reason(text);
    (!text.is_empty() && !text.starts_with('[')).then_some(text)
}

/// `0`, `00000`, `200`, KuCoin's `200000` or `ok`.
fn success(code: &str) -> bool {
    matches!(code, "200" | "200000")
        || code.bytes().all(|byte| byte == b'0')
        || code.eq_ignore_ascii_case("ok")
        || code.eq_ignore_ascii_case("success")
}

fn code_shaped(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.-".contains(&byte))
}

/// The exchanges' common error bodies: a code and a text, at the top or inside `error`.
#[derive(Deserialize)]
struct Body<'a> {
    #[serde(borrow, default, alias = "retCode")]
    code: Option<&'a RawValue>,
    #[serde(borrow, default, alias = "msg", alias = "retMsg")]
    message: Option<&'a RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a RawValue>,
}

/// The code and text of a reply the engine seals before the venue reads it (408, 429, 5xx).
pub(crate) fn reply(body: &str) -> (Option<String>, Option<String>) {
    // Serde would also read an array, by position.
    let read = |body: &str| {
        let body = body.trim_start();
        (body.starts_with('{'))
            .then(|| serde_json::from_str::<Body<'_>>(body).ok())
            .flatten()
            .map(|body| {
                (
                    body.code.and_then(scalar),
                    body.message.and_then(scalar),
                    body.error.map(|error| error.get().to_owned()),
                )
            })
            .unwrap_or_default()
    };
    let (mut code, mut text, inner) = read(body);
    if let Some(inner) = inner {
        if let Ok(name) = serde_json::from_str::<String>(&inner) {
            // `{"error":"rate_limited","message":"…"}` names a code; alone it is the text.
            if text.is_none() {
                text = Some(name);
            } else {
                code = code.or(Some(name));
            }
        } else {
            let (inner_code, inner_text, _) = read(&inner);
            code = code.or(inner_code);
            text = text.or(inner_text);
        }
    }
    (
        code.filter(|code| code_shaped(code) && !success(code)),
        text.and_then(|text| readable(&text)),
    )
}

fn scalar(value: &RawValue) -> Option<String> {
    let raw = value.get();
    let text = if raw.starts_with('"') {
        serde_json::from_str(raw).ok()?
    } else {
        raw.starts_with(|c: char| c == '-' || c.is_ascii_digit())
            .then(|| raw.to_owned())?
    };
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
#[path = "unknown_cause_tests.rs"]
mod tests;
