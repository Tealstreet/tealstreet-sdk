//! What an Unknown write shows the user besides "we couldn't confirm it": the exchange's
//! own code and text (TEAL-1221). Presentation only. Nothing here reads or changes an
//! outcome, so it can neither prove a refusal nor permit a resend.
use crate::engine::unknown_outcome::{OUTCOME_UNKNOWN, reported_command};
use crate::error::split_action;
use crate::log::code as log_code;
use crate::write_plan::ElementResult;
use crate::{Action, CommandId, Notice, Outcome, VenueError};
use serde::Deserialize;
use serde_json::value::RawValue;

const CODE_CHARS: usize = 64;
const BODY_CODE_CHARS: usize = 31;
const ENDINGS: [&str; 3] = [
    "confirm this change",
    "confirm this leverage change",
    "confirm this position mode change",
];

/// Where one of our unconfirmed sentences ends without naming a cause.
/// "We couldn't confirm this order" is left out, because NX matches that text exactly.
fn gap(message: &str) -> Option<usize> {
    ENDINGS.iter().find_map(|ending| {
        let end = message.find(ending)? + ending.len();
        let rest = &message[end..];
        (rest.is_empty() || rest == "." || rest.starts_with(". ")).then_some(end)
    })
}

/// Only our own unconfirmed sentence, which is no exchange text.
pub(crate) fn generic(message: &str) -> bool {
    let body = split_action(message).0.trim_end_matches('.');
    gap(body) == Some(body.len()) && !body.contains([':', ';', '.'])
}

/// The exchange's text, fit for a user: scrubbed, one line, bounded. A page or a text the
/// scrubber omits is no reason at all.
fn readable(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = reason(&text);
    // Our own "OKX HTTP 502: " before a page still says something.
    let text = match crate::diagnostic::page_start(text) {
        Some(page) => text[..page].trim_end_matches([':', ' ']),
        None => text,
    };
    if text.is_empty() || text.starts_with('[') || text.contains('{') {
        return None;
    }
    let text = crate::diagnostic::venue_reason(text);
    if text.is_empty() || text.starts_with('[') {
        return None;
    }
    Some(crate::diagnostic::short_reason(&text))
}

/// The reason inside a text some venue already worded: without our unconfirmed sentence
/// around it, or any advice to check, which the message gives once.
fn reason(text: &str) -> &str {
    let text = text.split(". Check your open orders").next().unwrap_or("");
    // The identities to reconcile stay in the diagnostic.
    let text = text.split("; reconcile ").next().unwrap_or("");
    let text = split_action(text).0;
    let text = gap_before_detail(text).map_or(text, |end| &text[end..]);
    let text = text.trim_end_matches('.');
    let text = match text.rsplit_once(". ") {
        Some((before, last)) if generic(last) => before,
        _ => text,
    };
    let text = text.strip_suffix("; check Open Orders").unwrap_or(text);
    if generic(text) { "" } else { text }
}

/// Where the detail starts in "… confirm this change: detail".
fn gap_before_detail(text: &str) -> Option<usize> {
    ENDINGS.iter().find_map(|ending| {
        let end = text.find(ending)? + ending.len();
        text[end..].starts_with(": ").then_some(end + 2)
    })
}

/// `0`, `00000`, `200`, KuCoin's `200000` or `ok`: a success code on an unconfirmed write
/// says nothing.
fn success(code: &str) -> bool {
    matches!(code, "200" | "200000")
        || code.bytes().all(|byte| byte == b'0')
        || code.eq_ignore_ascii_case("ok")
        || code.eq_ignore_ascii_case("success")
}

/// Whether a reply that no venue codec read holds a code here, and not a text.
fn code_shaped(code: &str) -> bool {
    (1..=BODY_CODE_CHARS).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

/// Whether one of our unconfirmed sentences already names `text` without quoting the exchange.
pub(crate) fn named_as_ours(message: &str, text: Option<&str>) -> bool {
    let Some(text) = text.and_then(readable) else {
        return false;
    };
    gap_before_detail(message)
        .is_some_and(|start| message[start..].starts_with(text.trim_end_matches('.')))
}

/// Names a text that can be our own in a sentence that names nothing yet.
pub(crate) fn name_as_ours(message: &mut String, text: &str) {
    if let Some(text) = readable(text) {
        insert(message, text.trim_end_matches('.'));
    }
}

fn cause(error: &VenueError) -> Option<String> {
    // Some venues keep a whole reply body as the text: only its own code and text are a reason,
    // since the rest can echo the request.
    let body = error
        .venue_message
        .as_deref()
        .and_then(|text| Some(envelope(&text[text.find('{')?..])));
    let (body_code, text) = match &body {
        Some((code, text)) => (code.as_deref(), text.as_deref()),
        None => (None, error.venue_message.as_deref()),
    };
    let code = error
        .venue_code
        .as_deref()
        .or(body_code)
        .and_then(readable)
        .filter(|code| code.chars().count() <= CODE_CHARS && !success(code));
    let text = text.and_then(readable);
    let text = text.as_deref().map(|text| text.trim_end_matches('.'));
    // A reply that claims a definite result is quoted: the change is still unconfirmed.
    let quoted = text
        .filter(|text| claims(error, code.is_some(), text))
        .map(|text| {
            let (ours, said) = after_status(text);
            format!("{ours}the exchange said \"{said}\"")
        });
    let text = quoted.as_deref().or(text);
    match (text, code) {
        (Some(text), Some(code)) if !text.contains(&code) => Some(format!("{text} ({code})")),
        (Some(text), _) => Some(text.to_owned()),
        (None, Some(code)) => Some(format!("exchange code {code}")),
        (None, None) => None,
    }
}

/// Our own "OKX HTTP 503: " before a reply's words, and those words.
fn after_status(text: &str) -> (&str, &str) {
    let ours = text.find("HTTP ").and_then(|at| {
        let end = at + "HTTP 000: ".len();
        let status = text.get(at + "HTTP ".len()..end)?.strip_suffix(": ")?;
        status.bytes().all(|b| b.is_ascii_digit()).then_some(end)
    });
    text.split_at(ours.unwrap_or(0))
}

/// Whether the text is an exchange's reply that reads as a definite failure, which an unknown
/// outcome is not. Only an exchange refuses; a failure can also be ours or the connection's.
fn claims(error: &VenueError, coded: bool, text: &str) -> bool {
    use crate::ErrorKind as K;
    if named_as_ours(&error.message, Some(text)) {
        return false;
    }
    let text = text.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| text.contains(word));
    let ours = matches!(error.kind, Some(K::Network | K::Internal));
    (coded || !ours) && says(&["fail"])
        || (coded || error.kind != Some(K::Network))
            && !text.contains("connection refused")
            && says(&["refus", "reject", "declin", "denied"])
}

/// Whether the message already says what the exchange said.
fn says(error: &VenueError) -> bool {
    [
        &error.venue_message.as_deref(),
        &error.venue_code.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(|fact| fact.trim().trim_end_matches('.'))
    .any(|fact| !fact.is_empty() && !generic(fact) && error.message.contains(fact))
}

fn name(error: &mut VenueError, cause: Option<String>) {
    if let Some(cause) = cause.filter(|_| !says(error)) {
        insert(&mut error.message, &cause);
    }
}

/// The aggregate's own native facts, unless they are a sibling's proven refusal or another
/// definite one: an earlier refusal is not why a later write went unconfirmed.
fn own_facts(error: &VenueError) -> bool {
    use crate::ErrorKind as K;
    if cause(error).is_none() {
        return false;
    }
    match error.elements.as_deref() {
        Some(rows) => !rows.iter().any(|row| {
            matches!(&row.result, ElementResult::NotSent { error: Some(refusal) }
                if refusal.venue_code == error.venue_code
                    && refusal.venue_message == error.venue_message)
        }),
        None => !matches!(
            error.kind,
            Some(K::Rejected | K::InvalidInput | K::InsufficientBalance)
        ),
    }
}

/// Names the cause in a final Unknown failure and in each of its Unknown legs, and returns
/// the command's, cleaned. A leg shows only its own request's reply: without one it keeps the
/// plain sentence, since the command's facts may be another leg's.
pub(crate) fn present(error: &mut VenueError) -> Option<String> {
    if error.outcome != Some(Outcome::Unknown) {
        return None;
    }
    let own = own_facts(error);
    let mut from_leg = None;
    if let Some(rows) = error.elements.as_deref_mut() {
        for row in &mut rows.0 {
            let ElementResult::Unknown { error: leg } = &mut row.result else {
                continue;
            };
            let cause = cause(leg);
            name(leg, cause.clone());
            // A leg its venue explained otherwise keeps its facts to itself.
            let named = |cause: &String| leg.message.contains(cause.as_str()) || says(leg);
            if from_leg.is_none() && cause.as_ref().is_some_and(named) {
                from_leg = Some((cause, leg.venue_code.clone(), leg.venue_message.clone()));
            }
        }
    }
    // The command's fields say what its message says. Its kind stays the engine's own.
    let named = match from_leg {
        Some((cause, code, message)) => {
            if error.venue_code.is_none() && error.venue_message.is_none() {
                error.venue_code = code;
                error.venue_message = message;
            }
            cause
        }
        None if own => cause(error),
        None => None,
    };
    name(error, named.clone());
    if let Some(cause) = &named
        && error.message.contains(cause.as_str())
    {
        return named;
    }
    // The venue worded its own reason. What follows it can name client order IDs, which logs omit.
    named
        .or_else(|| {
            let body = split_action(&error.message).0;
            let detail = &body[gap_before_detail(body)?..];
            detail.split(". ").next().and_then(readable)
        })
        .map(|cause| cause.split("; ").next().unwrap_or_default().to_owned())
}

/// The log events whose message can hold the exchange's reason.
pub(crate) fn names_cause(code: &str) -> bool {
    [OUTCOME_UNKNOWN, log_code::CHILD_LEG_FAILED].contains(&code)
}

/// The same cause in this command's queued log events, which its venue wrote before the
/// command was sealed. Only an event that still says just "we couldn't confirm it" changes.
pub(crate) fn log_cause(actions: &mut [Action], command: CommandId, cause: &str) {
    for action in actions {
        if let Action::Notice(Notice::Event(event)) = action
            && names_cause(event.code)
            && reported_command(&event.fields) == Some(command)
        {
            insert(&mut event.message, cause);
            event.message = crate::log::cap(std::mem::take(&mut event.message));
        }
    }
}

/// Adds the cause to one of our unconfirmed sentences that names none.
pub(crate) fn insert(message: &mut String, cause: &str) {
    if let Some(end) = gap(message) {
        message.insert_str(end, &format!(": {cause}"));
    }
}

/// The common error envelopes: a top-level code and text, or both inside `error`.
#[derive(Default, Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    code: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "retCode")]
    ret_code: Option<&'a RawValue>,
    #[serde(borrow, default)]
    msg: Option<&'a RawValue>,
    #[serde(borrow, default)]
    message: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "retMsg")]
    ret_msg: Option<&'a RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a RawValue>,
}

fn string(value: Option<&RawValue>) -> Option<String> {
    let value = value?.get();
    if value.starts_with('"') {
        serde_json::from_str::<String>(value).ok()
    } else {
        // A number is its own token; null, a flag, an object or a list is no code or text.
        value
            .starts_with(|c: char| c == '-' || c.is_ascii_digit())
            .then(|| value.to_owned())
    }
    .filter(|value| !value.trim().is_empty())
}

/// The code and text of an answer the engine seals without the venue's codec (408, 429, 5xx).
pub(crate) fn envelope(body: &str) -> (Option<String>, Option<String>) {
    let read = |body: &str| {
        // Serde would read an array as a struct, by position.
        let body = if body.trim_start().starts_with('{') {
            body
        } else {
            ""
        };
        let body = serde_json::from_str::<Envelope<'_>>(body).unwrap_or_default();
        let code = string(body.code).or_else(|| string(body.ret_code));
        let text = string(body.msg)
            .or_else(|| string(body.message))
            .or_else(|| string(body.ret_msg));
        (code, text, body.error.map(|error| error.get().to_owned()))
    };
    let (mut code, mut text, nested) = read(body);
    if let Some(nested) = nested {
        if nested.starts_with('{') {
            let (inner_code, inner_text, _) = read(&nested);
            code = code.or(inner_code);
            text = text.or(inner_text);
        } else if let Ok(name) = serde_json::from_str::<String>(&nested) {
            // `{"error":"rate_limited","message":"…"}` names a code; alone it is the text.
            if text.is_none() {
                text = Some(name);
            } else if code.is_none() {
                code = Some(name);
            }
        }
    }
    (
        code.filter(|code| code_shaped(code) && !success(code)),
        text,
    )
}

#[cfg(test)]
#[path = "unknown_cause_tests.rs"]
mod tests;
