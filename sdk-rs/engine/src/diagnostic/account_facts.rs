//! What an exchange's sentence says about the account and not about the order: unlabelled keys,
//! user and account numbers, addresses and the rest of a signed request. The TypeScript copy is
//! `redactAccountFacts` in `packages/service-telemetry/src/diagnosticRedaction.ts`; both read
//! the cases in `packages/service-telemetry/src/accountFactCases.json`.

const MARKER: &str = "[redacted]";
/// Whole names, lowercase without separators, whose number names the account.
const ACCOUNT_LABELS: [&str; 9] = [
    "uid",
    "userid",
    "subuid",
    "subaccount",
    "subaccountno",
    "accountindex",
    "accountno",
    "accountnumber",
    "memberid",
];
/// Parameters of a signed request that name the account, the order or the request's time.
const REQUEST_NAMES: [&str; 8] = [
    "account",
    "accountid",
    "subaccountid",
    "orderid",
    "clientorderid",
    "recvwindow",
    "timestamp",
    "nonce",
];

fn plain(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn edge(c: char) -> bool {
    "\"'`()[]{}<>,;:.!?#".contains(c)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn uuid(text: &str) -> bool {
    let parts: Vec<_> = text.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(part, len)| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 16 or more letters and digits in mixed case, as exchanges issue keys. A hex id has one case.
fn key_shaped(text: &str) -> bool {
    text.len() >= 16
        && text.bytes().all(|b| b.is_ascii_alphanumeric())
        && text.bytes().any(|b| b.is_ascii_digit())
        && text.bytes().any(|b| b.is_ascii_lowercase())
        && text.bytes().any(|b| b.is_ascii_uppercase())
}

fn v4(text: &str) -> bool {
    let parts: Vec<_> = text.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            digits(part) && part.len() <= 3 && part.parse::<u16>().is_ok_and(|n| n < 256)
        })
}

fn address(text: &str) -> bool {
    if v4(text) {
        return true;
    }
    // `fe80::1%eth0` names its interface and `::ffff:192.0.2.1` ends in the older form.
    let text = match text.rsplit_once('%') {
        Some((text, zone)) if zone.bytes().all(|b| b.is_ascii_alphanumeric()) => text,
        _ => text,
    };
    let (head, last) = text.rsplit_once(':').unwrap_or(("", text));
    let hex = |part: &str| part.len() <= 4 && part.bytes().all(|b| b.is_ascii_hexdigit());
    let count = text.split(':').count() + usize::from(v4(last));
    (count == 8 || text.contains("::") && (3..=8).contains(&count))
        && head.split(':').all(hex)
        && (hex(last) || v4(last))
}

/// `a=1&uid=2&recvWindow=3`, with or without the address before it.
fn request(text: &str) -> Option<String> {
    if !text.contains('&') {
        return None;
    }
    let mut changed = false;
    let parts: Vec<_> = text
        .split('&')
        .map(|part| {
            let Some((name, value)) = part.split_once('=') else {
                return part.to_owned();
            };
            let word = plain(name.rsplit('?').next().unwrap_or(name));
            if value.is_empty()
                || !(ACCOUNT_LABELS.contains(&word.as_str())
                    || REQUEST_NAMES.contains(&word.as_str()))
            {
                return part.to_owned();
            }
            changed = true;
            format!("{name}={MARKER}")
        })
        .collect();
    changed.then(|| parts.join("&"))
}

/// Whether this word, alone or after the one before it, names an order: "order", "order id".
fn names_order(word: &str) -> bool {
    matches!(word, "order" | "orders") || word.ends_with("orderid") || word.ends_with("orderids")
}

/// Removes the account facts from a sentence. One word alone is an id or a code, and stays, as
/// does an id that the sentence names as an order's or a request's.
pub(super) fn redact(text: &str) -> String {
    if !text.trim().contains(char::is_whitespace) {
        return text.to_owned();
    }
    let words = || text.split_whitespace().map(plain);
    let about_keys = words().any(|word| word.contains("key") || word.contains("passphrase"));
    let about_addresses = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("ip") || word.eq_ignore_ascii_case("ips"));
    let (mut earlier, mut before) = (String::new(), String::new());
    let mut order = false;
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        if let Some(clean) = request(word) {
            out.push_str(&clean);
            out.push_str(&piece[word.len()..]);
            (earlier, before, order) = (String::new(), String::new(), false);
            continue;
        }
        // An address's own leading `::` is no punctuation.
        let core = if word.starts_with("::") {
            word.trim_end_matches(edge)
        } else {
            word.trim_matches(edge)
        };
        let (name, value) = match core.split_once([':', '=']) {
            Some((name, value)) if !address(core) => (plain(name), value.trim_matches(edge)),
            _ => (String::new(), core),
        };
        let label = if name.is_empty() { &before } else { &name };
        let account = digits(value)
            && (ACCOUNT_LABELS.contains(&label.as_str())
                || name.is_empty()
                    && ACCOUNT_LABELS.contains(&format!("{earlier}{before}").as_str())
                || matches!(label.as_str(), "user" | "account") && value.len() >= 4);
        let named = order || names_order(&name);
        let key = !named && (key_shaped(value) || about_keys && uuid(value));
        if account || key || about_addresses && address(value) {
            let at = word.rfind(value).unwrap_or(0);
            out.push_str(&word[..at]);
            out.push_str(MARKER);
            out.push_str(&word[at + value.len()..]);
            out.push_str(&piece[word.len()..]);
        } else {
            out.push_str(piece);
        }
        let plain = plain(core);
        // "Signing request aB3…" names our own request; "Bad request: aB3…" names nothing.
        order = names_order(&plain)
            || plain == "request" && word == core
            || names_order(&name)
            || order
                && (matches!(plain.as_str(), "" | "id" | "ids" | "and")
                    || plain.bytes().any(|b| b.is_ascii_digit()));
        (earlier, before) = (before, plain);
    }
    out
}

/// A parser's message without the input it repeats.
pub(super) fn without_parser_input(text: &str) -> String {
    const INVALID: &str = "is not valid JSON";
    let mut text = text.to_owned();
    if let Some(end) = text.rfind(INVALID) {
        let start = text[..end]
            .find('"')
            .into_iter()
            .chain(text[..end].find("Unexpected token"))
            .min();
        if let Some(start) = start {
            text.replace_range(start..end + INVALID.len(), "invalid JSON");
        }
    }
    for lead in ["invalid type: string \"", "invalid value: string \""] {
        if let Some(at) = text.find(lead) {
            let start = at + lead.len() - 1;
            let end = text.rfind('"').filter(|end| *end > start);
            text.replace_range(start..end.map_or(text.len(), |end| end + 1), MARKER);
        }
    }
    text
}
