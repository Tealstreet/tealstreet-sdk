//! Diagnostic text shared by journal, formatting and telemetry sinks.
use serde::Deserialize;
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

/// 32+ characters of unbroken base64/hex is a key or a JWT segment, not prose.
/// A run with `/` is redacted whole only when it mixes cases and digits, so a
/// file path stays readable.
fn redact_run(run: &str, out: &mut String) {
    let mixed = run.chars().any(|c| c.is_ascii_lowercase())
        && run.chars().any(|c| c.is_ascii_uppercase())
        && run.chars().any(|c| c.is_ascii_digit());
    if run.contains('/') && run.len() >= 32 && mixed {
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

fn blank_len(text: &str) -> usize {
    text.find(|c: char| !matches!(c, ' ' | '\t'))
        .unwrap_or(text.len())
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
        out.push_str(&rest[..gap]);
        rest = after;
        if scheme {
            let spaced = scheme_len + blank_len(&rest[scheme_len..]);
            out.push_str(&rest[..spaced]);
            rest = &rest[spaced..];
        }
        let value = if let Some(quote) = quoted {
            let mut preceding_slashes = 0;
            rest.char_indices()
                .find_map(|(index, c)| {
                    let closes = c == quote && preceding_slashes == slashes;
                    preceding_slashes = if c == '\\' { preceding_slashes + 1 } else { 0 };
                    closes.then_some(index.saturating_sub(slashes))
                })
                .unwrap_or(rest.len())
        } else if rest.starts_with(['{', '[']) {
            rest.len()
        } else {
            value_len(rest)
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
    let lower = text.to_ascii_lowercase();
    let percent_encoded = text.as_bytes().windows(3).any(|bytes| {
        bytes[0] == b'%' && bytes[1].is_ascii_hexdigit() && bytes[2].is_ascii_hexdigit()
    });
    if text.contains('\\')
        || percent_encoded
        || ["&quot;", "&apos;", "&amp;", "&#"]
            .iter()
            .any(|encoding| lower.contains(encoding))
    {
        return "[diagnostic omitted]".into();
    }
    let text = redact_named(&text);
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

const HTML_PAGE: &str = "an HTML page";

fn is_page(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.trim_start().starts_with('<') || lower.contains("<html") || lower.contains("<!doctype")
}

/// A failed reply's body as a message may quote it: unchanged, unless a gateway
/// answered with a page of HTML.
pub fn reply_text(body: &str) -> &str {
    if is_page(body) { HTML_PAGE } else { body }
}

/// A venue's own words for a refusal, as one short line. A gateway can answer
/// with a page of HTML, which is never quoted.
pub fn venue_reason(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if is_page(&line) {
        return HTML_PAGE.into();
    }
    scrub_text(&line).chars().take(MAX_CHARS).collect()
}

/// A cleaned reason in brackets after a sentence, or nothing when the venue gave none.
pub fn bracketed(reason: &str) -> String {
    if reason.is_empty() {
        return String::new();
    }
    format!(" ({reason})")
}

/// Diagnostic serialization keeps the live error or transport value intact.
pub fn serialize_text<S: serde::Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&scrub(text))
}

pub fn serialize_optional_text<S: serde::Serializer, T: AsRef<str>>(
    text: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match text {
        Some(text) => serializer.serialize_some(&scrub(text.as_ref())),
        None => serializer.serialize_none(),
    }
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
        return "[diagnostic omitted]".into();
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
