//! What an Unknown write shows the user besides "we couldn't confirm it": the exchange's
//! own code and text (TEAL-1221). Presentation only. Nothing here reads or changes an
//! outcome, so it can neither prove a refusal nor permit a resend.
use crate::error::split_action;
use crate::write_plan::ElementResult;
use crate::{Outcome, VenueError};
use serde::Deserialize;
use serde_json::value::RawValue;

const TEXT_CHARS: usize = 160;
const CODE_CHARS: usize = 64;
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
    if text.is_empty() || text.starts_with(['<', '[']) || text.contains('{') {
        return None;
    }
    let text = crate::diagnostic::scrub_text(text);
    if text.is_empty() || text.starts_with('[') {
        return None;
    }
    Some(match text.char_indices().nth(TEXT_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_string(),
    })
}

/// The reason inside a text some venue already worded: without our unconfirmed sentence
/// around it, or any advice to check, which the message gives once.
fn reason(text: &str) -> &str {
    let text = text.split(". Check your open orders").next().unwrap_or("");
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

/// `0`, `00000` or `200`: a success code on an unconfirmed write says nothing.
fn success(code: &str) -> bool {
    code == "200" || code.bytes().all(|byte| byte == b'0')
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
    match (text, code) {
        (Some(text), Some(code)) if !text.contains(&code) => Some(format!("{text} ({code})")),
        (Some(text), _) => Some(text.to_owned()),
        (None, Some(code)) => Some(format!("exchange code {code}")),
        (None, None) => None,
    }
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
    if let Some(cause) = cause.filter(|_| !says(error))
        && let Some(end) = gap(&error.message)
    {
        error.message.insert_str(end, &format!(": {cause}"));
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

/// Names the cause in a final Unknown failure and in each of its Unknown legs. A leg still
/// waiting for its answer takes the command's facts, but only while no other unknown leg
/// has facts of its own: those would belong to that leg.
pub(crate) fn present(error: &mut VenueError) {
    if error.outcome != Some(Outcome::Unknown) {
        return;
    }
    let own = own_facts(error);
    let facts = (
        error.kind,
        error.cause_code,
        error.venue_code.clone(),
        error.venue_message.clone(),
    );
    let mut from_leg = None;
    if let Some(rows) = error.elements.as_deref_mut() {
        let mut unknown: Vec<&mut VenueError> = rows
            .0
            .iter_mut()
            .filter_map(|row| match &mut row.result {
                ElementResult::Unknown { error } => Some(&mut **error),
                _ => None,
            })
            .collect();
        let refusal = !own && (facts.2.is_some() || facts.3.is_some());
        if !refusal && unknown.iter().all(|leg| cause(leg).is_none()) {
            for leg in &mut unknown {
                leg.kind = leg.kind.or(facts.0);
                leg.cause_code = leg.cause_code.or(facts.1);
                if own {
                    leg.venue_code.clone_from(&facts.2);
                    leg.venue_message.clone_from(&facts.3);
                }
            }
        }
        for leg in unknown {
            let cause = cause(leg);
            name(leg, cause.clone());
            // A leg its venue explained otherwise keeps its facts to itself.
            if from_leg.is_none() && cause.is_some() && says(leg) {
                from_leg = Some((cause, leg.venue_code.clone(), leg.venue_message.clone()));
            }
        }
    }
    // The command's fields say what its message says. Its kind stays the engine's own.
    let named = match from_leg {
        Some((cause, code, message)) => {
            if facts.2.is_none() && facts.3.is_none() {
                error.venue_code = code;
                error.venue_message = message;
            }
            cause
        }
        None if own => cause(error),
        None => None,
    };
    name(error, named);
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
    (code.filter(|code| !success(code)), text)
}

#[cfg(test)]
#[path = "unknown_cause_tests.rs"]
mod tests;
