//! Native diagnostic text shared by journal, formatting and telemetry sinks.
/// Key names whose value is a credential, whatever follows them.
const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "cookie",
    "secret",
    "passphrase",
    "password",
    "privatekey",
    "private_key",
    "signingkey",
    "signing_key",
    "access-key",
    "access_key",
    "secondary_key",
    "apikey",
    "api_key",
    "api-key",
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
    let mut rest = text;
    while let Some(at) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        out.push_str(&rest[..at]);
        let url = &rest[at..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | ']' | ','))
            .unwrap_or(url.len());
        let (url, after) = url.split_at(end);
        match url.find(['?', '#']) {
            Some(query) => {
                out.push_str(&url[..query]);
                out.push_str("?[redacted]");
            }
            None => out.push_str(url),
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
    text.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | ',' | ';' | '}'))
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
        let gap = rest
            .find(|c: char| !matches!(c, '=' | ':' | '"' | '\'' | ' ' | '\t'))
            .unwrap_or(rest.len());
        let quoted = rest[..gap]
            .chars()
            .next_back()
            .filter(|c| matches!(c, '"' | '\''));
        let after = &rest[gap..];
        let scheme_len = value_len(after);
        let scheme =
            ["bearer", "basic"].contains(&after[..scheme_len].to_ascii_lowercase().as_str());
        if !scheme && !rest[..gap].contains(['=', ':']) {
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
            let mut escaped = false;
            rest.char_indices()
                .find_map(|(index, c)| {
                    if escaped {
                        escaped = false;
                        return None;
                    }
                    if c == '\\' {
                        escaped = true;
                        return None;
                    }
                    (c == quote).then_some(index)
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

/// Scrubs diagnostic text; the captured authentication subject is separate.
fn scrub_text(text: &str) -> String {
    if text.contains("PRIVATE KEY-----") {
        return "[redacted private key]".into();
    }
    let text = redact_named(&strip_query(text));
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
    if text.len() > MAX_DIAGNOSTIC_BYTES || depth >= MAX_DIAGNOSTIC_DEPTH {
        return "[diagnostic omitted]".into();
    }
    if let Ok(mut value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) =
        serde_json::from_str(text)
    {
        scrub_value(&mut value, depth + 1);
        return value.to_string();
    }
    scrub_text(text)
}

fn scrub_value(value: &mut serde_json::Value, depth: usize) {
    if depth >= MAX_DIAGNOSTIC_DEPTH {
        *value = "[diagnostic omitted]".into();
        return;
    }
    match value {
        serde_json::Value::Object(fields) => {
            let request_diagnostic = depth == 1
                && matches!(
                    fields.get("event").and_then(serde_json::Value::as_str),
                    Some("sign.timeout" | "sign.response_unmatched")
                );
            let legacy_error = depth == 1
                && fields
                    .get("message")
                    .is_some_and(serde_json::Value::is_string)
                && matches!(
                    fields.get("outcome").and_then(serde_json::Value::as_str),
                    Some("unknown" | "notSent" | "rejected" | "unsupported")
                );
            for (key, value) in fields {
                // Only the existing closed signer event may retain its request-ID digest.
                if request_diagnostic
                    && key == "request_id_hash"
                    && value
                        .as_str()
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    continue;
                }
                // Legacy error IDs are reconciliation evidence, not diagnostic text.
                if legacy_error
                    && key == "partialOrderIds"
                    && let serde_json::Value::Array(ids) = value
                {
                    for id in ids {
                        if !id.as_str().is_some_and(reconciliation_id) {
                            scrub_value(id, depth + 1);
                        }
                    }
                    continue;
                }
                if sensitive_key(key) {
                    *value = "[redacted]".into();
                } else {
                    scrub_value(value, depth + 1);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                scrub_value(value, depth + 1);
            }
        }
        serde_json::Value::String(text) => *text = scrub_at(text, depth + 1),
        _ => {}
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
