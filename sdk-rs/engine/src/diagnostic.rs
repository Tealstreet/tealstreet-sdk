//! Diagnostic text shared by journal, formatting and telemetry sinks.
use serde::Deserialize;
const REDACTED: &str = "[redacted]";
/// Characters a host gets of the exchange's own text beside the message.
const KEPT_CHARS: usize = 200;
const SENTENCE_CHARS: usize = 160;
/// Key names whose value is a credential, whatever follows them.
const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "cookie",
    "secret",
    "passphrase",
    "password",
    "privatekey",
    "private_key",
    "private-key",
    "signingkey",
    "signing_key",
    "signing-key",
    "access-key",
    "access_key",
    "access-sign",
    "access_sign",
    "secondary_key",
    "apikey",
    "api_key",
    "api-key",
    "listenkey",
    "listen_key",
    "apisecret",
    "proxykey",
    "proxytoken",
    "token",
    "mnemonic",
    "seed",
    "signature",
];

pub fn sensitive_key(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    word == "key" || SENSITIVE_KEYS.iter().any(|key| word.contains(key))
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+')
}

/// `/api/v2/position/getPositionMode`: digits only in a version, so it names an endpoint.
fn api_path(run: &str) -> bool {
    run.strip_prefix('/').is_some_and(|path| {
        path.split('/').all(|part| {
            let digits = |text: &str| text.bytes().any(|byte| byte.is_ascii_digit());
            !digits(part)
                || part.len() <= 3
                    && part
                        .strip_prefix('v')
                        .is_some_and(|version| version.bytes().all(|byte| byte.is_ascii_digit()))
        })
    })
}

/// 32+ characters of unbroken base64/hex is a key or a JWT segment, not prose.
/// A run with `/` is redacted whole only when it mixes cases and digits, so a
/// file path stays readable, as does an API path.
fn redact_run(run: &str, out: &mut String) {
    let mixed = run.chars().any(|c| c.is_ascii_lowercase())
        && run.chars().any(|c| c.is_ascii_uppercase())
        && run.chars().any(|c| c.is_ascii_digit());
    if run.contains('/') && run.len() >= 32 && mixed && !api_path(run) {
        out.push_str("[redacted]");
        return;
    }
    for (i, segment) in run.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        let body = segment.trim_end_matches('=');
        if body.len() >= 32 && body.chars().all(key_char) {
            out.push_str("[redacted]");
        } else {
            out.push_str(segment);
        }
    }
}

/// Everything after a URL's path (query and fragment) is dropped: a signed
/// venue request carries its key and signature there.
fn strip_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let lower = text.to_ascii_lowercase();
    let mut rest = text;
    while let Some(at) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| lower[text.len() - rest.len()..].find(scheme))
        .min()
    {
        out.push_str(&rest[..at]);
        let url = &rest[at..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            .unwrap_or(url.len());
        let (url, after) = url.split_at(end);
        let scheme_end = url.find("://").unwrap() + 3;
        let authority_end = url[scheme_end..]
            .find(['/', '?', '#'])
            .map_or(url.len(), |i| scheme_end + i);
        let url = if let Some(at) = url[scheme_end..authority_end].rfind('@') {
            format!(
                "{}[redacted]@{}",
                &url[..scheme_end],
                &url[scheme_end + at + 1..]
            )
        } else {
            url.to_owned()
        };
        match url.find(['?', '#']) {
            Some(query) => {
                out.push_str(&url[..query]);
                out.push_str("?[redacted]");
            }
            None => out.push_str(&url),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// A value runs to whitespace or a delimiter.
fn value_len(text: &str) -> usize {
    text.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
        .unwrap_or(text.len())
}

/// A `{…}` or `[…]` value runs to its own closing bracket, or to the end without one, and to
/// the end of the word around that.
fn nested_len(text: &str) -> usize {
    let (mut depth, mut quoted) = (0, false);
    for (index, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '{' | '[' if !quoted => depth += 1,
            '}' | ']' if !quoted => depth -= 1,
            _ => {}
        }
        if depth == 0 && !quoted {
            return index + value_len(&text[index..]);
        }
    }
    text.len()
}

fn blank_len(text: &str) -> usize {
    text.find(|c: char| !matches!(c, ' ' | '\t'))
        .unwrap_or(text.len())
}

/// Words that start a reason after a sentence's "key:". Any other word there is a value.
const REASON_WORDS: &[&str] = &[
    "access",
    "account",
    "deleted",
    "disabled",
    "does",
    "expired",
    "inactive",
    "incorrect",
    "insufficient",
    "invalid",
    "ip",
    "is",
    "missing",
    "no",
    "not",
    "permission",
    "revoked",
    "this",
    "unauthorized",
    "unknown",
    "wrong",
    "your",
];

fn reason_word(text: &str) -> bool {
    let word = text[..value_len(text)].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
    REASON_WORDS
        .iter()
        .any(|known| word.eq_ignore_ascii_case(known))
}

/// A credential named by its key (`api_key = …`, `"secret": "…"`,
/// `Authorization:\tBearer …`) loses its value. Quotes, spaces and tabs may
/// surround the `=` or `:`; an auth scheme word needs no separator.
fn redact_named(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(word_char) {
        let end = rest[start..]
            .find(|c: char| !word_char(c))
            .map_or(rest.len(), |len| start + len);
        out.push_str(&rest[..end]);
        let named = sensitive_key(&rest[start..end]);
        let prose = rest[start..end].eq_ignore_ascii_case("key");
        rest = &rest[end..];
        if !named {
            continue;
        }
        let before_separator = rest
            .find(|c: char| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\'))
            .unwrap_or(rest.len());
        let separator = rest[before_separator..].starts_with(['=', ':']);
        let mut gap = before_separator;
        if separator {
            gap += 1;
            gap += rest[gap..].len() - rest[gap..].trim_start().len();
        }
        let slashes = rest[gap..].bytes().take_while(|b| *b == b'\\').count();
        let quoted = rest[gap + slashes..]
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''));
        if quoted.is_some() {
            gap += slashes + 1;
        }
        let after = &rest[gap..];
        let scheme_len = value_len(after);
        let scheme =
            ["bearer", "basic"].contains(&after[..scheme_len].to_ascii_lowercase().as_str());
        if !scheme && !separator {
            continue;
        }
        // "refused the API key: expired" gives a reason, not the key.
        if prose
            && !scheme
            && quoted.is_none()
            && rest[..gap].starts_with(':')
            && gap > 1
            && reason_word(after)
        {
            continue;
        }
        out.push_str(&rest[..gap]);
        rest = after;
        if scheme {
            let spaced = scheme_len + blank_len(&rest[scheme_len..]);
            out.push_str(&rest[..spaced]);
            rest = &rest[spaced..];
        }
        let value = if quoted.is_none() && rest.starts_with(REDACTED) {
            // Already cleaned: the sentence's own punctuation after it stays.
            let word = &rest[REDACTED.len()..value_len(rest)];
            REDACTED.len()
                + word
                    .trim_end_matches(['.', ',', ';', ':', '!', '?', ')'])
                    .len()
        } else if let Some(quote) = quoted {
            let mut preceding_slashes = 0;
            rest.char_indices()
                .find_map(|(index, c)| {
                    let closes = c == quote && preceding_slashes == slashes;
                    preceding_slashes = if c == '\\' { preceding_slashes + 1 } else { 0 };
                    closes.then_some(index.saturating_sub(slashes))
                })
                .unwrap_or(if rest.starts_with(REDACTED) {
                    REDACTED.len()
                } else {
                    rest.len()
                })
        } else if rest.starts_with(['{', '[']) {
            nested_len(rest)
        } else {
            // A full stop that ends the sentence is not the value's.
            let value = value_len(rest);
            match rest[..value].strip_suffix('.') {
                Some(word) if value < rest.len() => word.len(),
                _ => value,
            }
        };
        if value > 0 {
            out.push_str("[redacted]");
            rest = &rest[value..];
        }
    }
    out.push_str(rest);
    out
}

/// Scrubs plain diagnostic text without parsing it as JSON, the smaller path
/// for wasm callers; the captured authentication subject is separate.
pub fn scrub_text(text: &str) -> String {
    if text.contains("PRIVATE KEY-----") {
        return "[redacted private key]".into();
    }
    let text = strip_query(text);
    if encoded(&text) {
        return "[diagnostic omitted]".into();
    }
    redact_runs(&redact_named(&text))
}

fn encoded(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains('\\')
        || text.as_bytes().windows(3).any(|bytes| {
            bytes[0] == b'%' && bytes[1].is_ascii_hexdigit() && bytes[2].is_ascii_hexdigit()
        })
        || ["&quot;", "&apos;", "&amp;", "&#"]
            .iter()
            .any(|encoding| lower.contains(encoding))
}

fn redact_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if key_char(c) || c == '/' || c == '=' {
            run.push(c);
            continue;
        }
        redact_run(&run, &mut out);
        run.clear();
        out.push(c);
    }
    redact_run(&run, &mut out);
    out
}

/// One line, without control, direction or zero-width characters.
fn plain_line(text: &str) -> String {
    let invisible = |c: &char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        let from = out.len();
        if from > 0 {
            out.push(' ');
        }
        let start = out.len();
        out.extend(word.chars().filter(|c| !invisible(c)));
        if out.len() == start {
            out.truncate(from);
        }
    }
    out
}

/// Where a page of HTML starts in a reply.
pub(crate) fn page_start(line: &str) -> Option<usize> {
    if line.starts_with('<') {
        return Some(0);
    }
    let lower = line.to_ascii_lowercase();
    ["<html", "<!doctype"]
        .iter()
        .filter_map(|tag| lower.find(tag))
        .min()
}

/// A cleaned reason short enough to stand inside a sentence.
pub fn short_reason(text: &str) -> String {
    match text.char_indices().nth(SENTENCE_CHARS) {
        Some((end, _)) => {
            let end = text[..end].rfind(' ').unwrap_or(end);
            format!("{}…", text[..end].trim_end())
        }
        None => text.to_owned(),
    }
}

/// A venue's own words as a host gets them: one short line, cut between words. A gateway can
/// answer with a page of HTML, which is never quoted. Cleaning it again changes nothing.
pub fn venue_reason(text: &str) -> String {
    let line = plain_line(text);
    if page_start(&line).is_some() {
        return "an HTML page".into();
    }
    let mut reason = scrub_text(&line);
    if let Some((end, _)) = reason.char_indices().nth(KEPT_CHARS) {
        let end = reason[..end].rfind(' ').unwrap_or(end);
        reason.truncate(end);
    }
    reason
}

/// A cleaned reason in brackets after a sentence, or nothing when the venue gave none.
pub fn bracketed(reason: &str) -> String {
    if reason.is_empty() {
        return String::new();
    }
    format!(" ({reason})")
}

/// Leaves out each encoded word up to the next whitespace, with the value it opens: the words
/// to its closing quote, or the one after its separator.
fn drop_encoded(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut words = text.split(' ');
    while let Some(word) = words.next() {
        if !encoded(word) {
            out.push(word);
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if word.matches('"').count() % 2 == 1 {
            let closes = words.clone().position(|word| word.contains('"'));
            words.nth(closes.unwrap_or(0));
        } else if [":", "=", "%3a", "%3d"]
            .iter()
            .any(|end| lower.ends_with(end))
        {
            words.next();
        }
    }
    out.join(" ")
}

/// An engine error's message as a host gets it. The sentence and its closing action stay, at
/// any length; cleaning it again changes nothing.
pub fn clean_message(text: &str) -> String {
    if text.contains("PRIVATE KEY-----") {
        return "[redacted private key]".into();
    }
    let text = plain_line(text);
    if text.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok()
    {
        return scrub(&text);
    }
    let action = crate::error::split_action(&text).1.unwrap_or_default();
    let closing = match text.len() - action.len() {
        at if action.is_empty() => at,
        at => text[..at].rfind(". ").unwrap_or(at),
    };
    let (said, action) = text.split_at(closing);
    let said = redact_runs(&drop_encoded(&redact_named(&strip_query(said))));
    format!("{said}{action}")
}

pub fn serialize_message<S: serde::Serializer>(
    text: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&clean_message(text))
}

pub fn serialize_optional_message<S: serde::Serializer, T: AsRef<str>>(
    text: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_some(&text.as_ref().map(|text| clean_message(text.as_ref())))
}

pub fn serialize_kept<S: serde::Serializer, T: AsRef<str>>(
    text: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_some(&text.as_ref().map(|text| venue_reason(text.as_ref())))
}

/// Diagnostic serialization keeps the live error or transport value intact.
pub fn serialize_text<S: serde::Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&scrub(text))
}

const MAX_DIAGNOSTIC_BYTES: usize = 65_536;
const MAX_DIAGNOSTIC_DEPTH: usize = 16;

/// A detached diagnostic copy, including nested JSON and quoted credentials.
pub fn scrub(text: &str) -> String {
    scrub_at(text, 0)
}

fn scrub_at(text: &str, depth: usize) -> String {
    use serde::de::DeserializeSeed;
    if text.len() > MAX_DIAGNOSTIC_BYTES || depth >= MAX_DIAGNOSTIC_DEPTH {
        return "[diagnostic omitted]".into();
    }
    if text.trim_start().starts_with(['{', '[']) {
        let mut parser = serde_json::Deserializer::from_str(text);
        let visitor = DiagnosticJson {
            depth,
            preserve_ids: depth == 0 && legacy_error(text),
            preserve_hash: depth == 0
                && diagnostic_event(text, &["sign.timeout", "sign.response_unmatched"]),
            preserve_attempt: depth == 0 && diagnostic_event(text, &["hosted.admission_refused"]),
        };
        if let Ok(clean) = visitor.deserialize(&mut parser)
            && parser.end().is_ok()
        {
            return clean;
        }
        // Our own marks, or a venue's "[code] reason", are no JSON.
        if text.trim_start().starts_with('{') {
            return "[diagnostic omitted]".into();
        }
    }
    scrub_text(text)
}

fn diagnostic_event(text: &str, events: &[&str]) -> bool {
    #[derive(serde::Deserialize)]
    struct Role {
        event: String,
    }
    serde_json::from_str::<Role>(text).is_ok_and(|role| events.contains(&role.event.as_str()))
}

fn legacy_error(text: &str) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Legacy {
        message: String,
        partial_order_ids: Vec<String>,
        partial_order_count: usize,
        total_order_count: Option<usize>,
        failed_order_index: Option<usize>,
    }
    serde_json::from_str::<Legacy>(text).is_ok_and(|legacy| {
        let _ = (
            legacy.message,
            legacy.total_order_count,
            legacy.failed_order_index,
        );
        legacy.partial_order_count == legacy.partial_order_ids.len()
    })
}

struct DiagnosticJson {
    depth: usize,
    preserve_ids: bool,
    preserve_hash: bool,
    preserve_attempt: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for DiagnosticJson {
    type Value = String;

    fn deserialize<D: serde::Deserializer<'de>>(self, parser: D) -> Result<String, D::Error> {
        if self.depth >= MAX_DIAGNOSTIC_DEPTH {
            serde::de::IgnoredAny::deserialize(parser)?;
            return Ok(r#""[diagnostic omitted]""#.into());
        }
        parser.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for DiagnosticJson {
    type Value = String;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("diagnostic JSON")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> {
        serde_json::to_string(&scrub_at(value, self.depth + 1)).map_err(E::custom)
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<String, E> {
        Ok(value.to_string())
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<String, E> {
        Ok(value.to_string())
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<String, E> {
        Ok(value.to_string())
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<String, E> {
        serde_json::to_string(&value).map_err(E::custom)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<String, E> {
        Ok("null".into())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut items: A) -> Result<String, A::Error> {
        let mut clean = Vec::new();
        while let Some(value) = items.next_element_seed(DiagnosticJson {
            depth: self.depth + 1,
            preserve_ids: false,
            preserve_hash: false,
            preserve_attempt: false,
        })? {
            clean.push(value);
        }
        Ok(format!("[{}]", clean.join(",")))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut fields: A) -> Result<String, A::Error> {
        use serde::de::Error;
        let mut clean = Vec::new();
        while let Some(key) = fields.next_key::<String>()? {
            let value = if sensitive_key(&key) {
                fields.next_value::<serde::de::IgnoredAny>()?;
                r#""[redacted]""#.into()
            } else if self.preserve_ids && key == "partialOrderIds" {
                let ids = fields.next_value::<Vec<String>>()?;
                let ids: Vec<_> = ids
                    .into_iter()
                    .map(|id| {
                        if reconciliation_id(&id) {
                            id
                        } else {
                            scrub(&id)
                        }
                    })
                    .collect();
                serde_json::to_string(&ids).map_err(A::Error::custom)?
            } else if (self.preserve_hash && key == "request_id_hash")
                || (self.preserve_attempt && key == "attempt_id")
            {
                let width = if key == "request_id_hash" { 64 } else { 32 };
                let hash = fields.next_value::<Option<String>>()?;
                let clean = hash.map(|hash| {
                    if hash.len() == width && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                        hash
                    } else {
                        scrub(&hash)
                    }
                });
                serde_json::to_string(&clean).map_err(A::Error::custom)?
            } else {
                fields.next_value_seed(DiagnosticJson {
                    depth: self.depth + 1,
                    preserve_ids: false,
                    preserve_hash: false,
                    preserve_attempt: false,
                })?
            };
            clean.push(format!(
                "{}:{value}",
                serde_json::to_string(&key).map_err(A::Error::custom)?
            ));
        }
        Ok(format!("{{{}}}", clean.join(",")))
    }
}

fn reconciliation_id(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if text.len() <= 78 && text.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if matches!(text.len(), 32 | 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if let Some(hex) = text.strip_prefix("0x")
        && !hex.is_empty()
        && hex.len() <= 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }
    let parts: Vec<_> = text.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(part, len)| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit()))
}
