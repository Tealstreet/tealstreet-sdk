//! Test-only helpers shared by venue crates (`features = ["test-support"]`).
use crate::book::Book;
use crate::{Action, Command, Cx, Engine, Event, HttpRequest, Response, SocketId, TimerId, Venue};

/// Wraps a venue so a test can drive one of its private request helpers from
/// `start` and observe the emitted requests; every event handler is inert.
pub struct ProbeVenue<V, F> {
    pub venue: V,
    start: F,
}

impl<V: Venue, F: FnMut(&mut V, &mut Cx<'_, V::Pending>)> ProbeVenue<V, F> {
    pub fn new(venue: V, start: F) -> Self {
        Self { venue, start }
    }
}

impl<V: Venue, F: FnMut(&mut V, &mut Cx<'_, V::Pending>)> Venue for ProbeVenue<V, F> {
    type Pending = V::Pending;
    fn managed_sockets() -> bool {
        V::managed_sockets()
    }
    fn http_mutation_barriers() -> bool {
        V::http_mutation_barriers()
    }
    fn http_plans() -> bool {
        V::http_plans()
    }
    fn start(&mut self, cx: &mut Cx<'_, V::Pending>) {
        (self.start)(&mut self.venue, cx);
    }
    fn on_open(&mut self, _: &mut Cx<'_, V::Pending>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, V::Pending>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, V::Pending>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, V::Pending>, _: V::Pending, _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, V::Pending>, _: V::Pending, _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, V::Pending>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, V::Pending>, _: Command) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// Drain the engine's queued actions, keeping only HTTP requests.
pub fn http_requests<V: Venue>(engine: &mut Engine<V>) -> Vec<HttpRequest> {
    engine
        .drain_actions()
        .filter_map(|action| match action {
            Action::Http(request) => Some(request),
            _ => None,
        })
        .collect()
}

/// `prepared_actions` at the latest handled event's time: managed requests
/// leave only through preparation, so fixtures that drained after `handle`
/// prepare at that same instant.
pub fn prepared_now<V: Venue>(engine: &mut Engine<V>) -> Vec<Action> {
    let now = engine.dispatch_now();
    prepared_actions(engine, now)
}

/// The latest event time, for native drivers that prepare after handle.
pub fn dispatch_now<V: Venue>(engine: &Engine<V>) -> f64 {
    engine.dispatch_now()
}

/// Immediate fake routes for native venue fixtures. Physical HTTP is returned
/// only after prepare, bind and the engine's final synchronous release claim.
/// Delayed pacing/routes and delegated signing deliberately remain unsupported, so a placement
/// is not spaced here; `ladder` drives that.
pub fn prepared_actions<V: Venue>(engine: &mut Engine<V>, now: f64) -> Vec<Action> {
    let mut resources = Routes::new();
    engine.space_orders(false);
    let actions = routed_actions(engine, now, &mut resources);
    // A Session-parked call keeps its prepared route until the venue's announce
    // re-prepares it, which a later call drives as a fresh preparation.
    #[cfg(feature = "session-bearer")]
    resources.retain(|request, _| !engine.http_bearer_parked(*request));
    assert!(
        resources.is_empty(),
        "parked external signing is unsupported by the immediate fixture"
    );
    actions
}

/// The routes prepared but not yet released, for `spaced_actions`.
pub type Routes =
    std::collections::HashMap<crate::RequestId, (crate::request_context::Preparation, u64)>;

/// `prepared_actions` with a placement's orders spaced as in production: one whose turn is later
/// stays in `routes` until the caller fires its timer.
pub fn spaced_actions<V: Venue>(
    engine: &mut Engine<V>,
    now: f64,
    routes: &mut Routes,
) -> Vec<Action> {
    engine.space_orders(true);
    routed_actions(engine, now, routes)
}

fn routed_actions<V: Venue>(
    engine: &mut Engine<V>,
    now: f64,
    resources: &mut Routes,
) -> Vec<Action> {
    use crate::request_context::{Claim, GroupClaim, GroupPacket, HttpAction, Prepared};
    use std::collections::{HashMap, VecDeque};

    engine.prepare_dispatch(now);
    let mut queue = VecDeque::from(engine.drain_actions().collect::<Vec<_>>());
    let mut groups: HashMap<crate::RequestId, GroupPacket> = HashMap::new();
    let mut actions = Vec::new();
    let mut count = 0;
    while let Some(action) = queue.pop_front() {
        count += 1;
        assert!(
            count <= 65_536,
            "prepared fixture action loop exceeded its bound"
        );
        let action = if matches!(
            action,
            Action::SignedOutbound {
                attempt: crate::RequestId(0),
                ..
            }
        ) {
            let binding =
                crate::WebSocketWriteBinding::from_action(action).expect("typed socket binding");
            let _ = engine.claim_websocket_write(
                now,
                binding,
                &mut |socket, text, commit: &mut crate::WebSocketCommit<'_>| {
                    let mut text = Some(text);
                    commit(&mut || {
                        actions.push(Action::WsSend {
                            socket,
                            text: text.take().expect("one handoff"),
                        });
                        true
                    })
                },
            );
            for action in engine.drain_actions().collect::<Vec<_>>().into_iter().rev() {
                queue.push_front(action);
            }
            continue;
        } else {
            action
        };
        let Action::ManagedHttp(action) = action else {
            actions.push(action);
            continue;
        };
        match *action {
            HttpAction::Prepare {
                preparation,
                request,
                ..
            } => {
                if !engine.http_preparation_pending(preparation) {
                    continue;
                }
                assert_eq!(request.id, preparation.attempt().request);
                let id = request.id.0;
                assert!(
                    resources.insert(request.id, (preparation, id)).is_none(),
                    "fixture route replaced without cancellation"
                );
                engine.http_prepared(
                    now,
                    preparation,
                    Prepared {
                        id,
                        expires_at: None,
                    },
                );
            }
            HttpAction::Bind {
                preparation,
                permit,
                request,
            } => {
                assert_eq!(
                    resources.remove(&request.id),
                    Some((preparation, permit.prepared_id())),
                    "fixture bind needs its exact prepared route"
                );
                match engine.claim_http(now, permit) {
                    Ok(Claim::Released(_)) => actions.push(Action::Http(request)),
                    Ok(Claim::WaitUntil(_)) => {
                        panic!("delayed prepared fixture pacing is unsupported")
                    }
                    Err(_) => {} // Engine publishes the typed preparation failure/reprepare.
                }
            }
            HttpAction::BindGroup { permit, members } => {
                if !engine.http_group_pending(&permit) {
                    continue;
                }
                for mut member in members {
                    let request = member.preparation.attempt().request;
                    let current = permit
                        .members()
                        .iter()
                        .find(|p| p.attempt().request == request)
                        .unwrap();
                    assert_eq!(
                        resources.get(&request),
                        Some(&(member.preparation, current.prepared_id()))
                    );
                    if let Some(packet) = member.request.take() {
                        assert_eq!(packet.id, request);
                        assert!(
                            groups
                                .insert(
                                    request,
                                    GroupPacket {
                                        preparation: member.preparation,
                                        request: Some(packet)
                                    }
                                )
                                .is_none()
                        );
                    } else {
                        assert!(
                            groups
                                .get(&request)
                                .is_some_and(|packet| packet.preparation == member.preparation
                                    && packet.request.is_some())
                        );
                    }
                }
                match engine.claim_http_group(now, permit.clone()) {
                    Ok(GroupClaim::Released(_)) => {
                        for token in permit.members() {
                            let request = token.attempt().request;
                            let mut member = groups.remove(&request).unwrap();
                            resources.remove(&request);
                            actions.push(Action::Http(member.request.take().unwrap()));
                        }
                    }
                    Ok(GroupClaim::WaitUntil(_)) => {
                        panic!("delayed group fixture pacing is unsupported")
                    }
                    Err(_) => {}
                }
            }
            HttpAction::Cancel { preparation, .. } => {
                let request = preparation.attempt().request;
                if resources
                    .get(&request)
                    .is_some_and(|(token, _)| *token == preparation)
                {
                    resources.remove(&request);
                    groups.remove(&request);
                }
            }
        }
        // Preserve progress/receipt order at each handoff, rather than moving
        // an earlier packet behind all later sibling actions.
        for action in engine.drain_actions().collect::<Vec<_>>().into_iter().rev() {
            queue.push_front(action);
        }
    }
    actions
}

/// Explicit fixture injection for BOTH identity and signing. Never a production default.
pub fn seeded_entropy(seed: u64) -> crate::entropy::Entropy {
    fn source(mut state: u64) -> crate::entropy::Fill {
        Box::new(move |bytes| {
            for byte in bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = state as u8;
            }
            Ok(())
        })
    }
    crate::entropy::Entropy::new(
        source(seed.max(1)),
        source((seed ^ 0xa076_1d64_78bd_642f).max(1)),
    )
}

/// Tests explicitly choose reproducible signing entropy as well as identities.
pub fn seeded_engine<V: Venue>(venue: V) -> Engine<V> {
    Engine::new(venue, Some(seeded_entropy(0x7365_6564_6564_4944))).unwrap()
}

/// Permanently exhaust the order-read admission domain for lifecycle controls.
pub fn exhaust_order_snapshots(store: &mut crate::Store) {
    store.exhaust_order_snapshots_for_test();
}

/// The recorded venue error payloads that pin a family's classification
/// (`tests/fixtures/errors/<case>.json`; RUST_ERROR_CLASSIFICATION.md, "Recorded-payload
/// corpus"). Loading checks provenance and redaction; the venue test drives each body.
pub mod error_corpus {
    use crate::{ErrorKind, Outcome};
    use serde::Deserialize;
    use std::path::Path;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Fixture {
        pub source: Source,
        pub captured_at: String,
        pub endpoint: String,
        #[serde(default)]
        pub channel: Option<String>,
        #[serde(default)]
        pub http_status: Option<u16>,
        /// The reply text exactly as received, after redaction.
        pub body: String,
        #[serde(default)]
        pub doc_url: Option<String>,
        pub expect: Expect,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Source {
        Live,
        Docs,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Expect {
        pub kind: Option<ErrorKind>,
        pub outcome: Option<Outcome>,
        pub path: Pinned,
    }

    /// The production path the fixture is driven through.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Pinned {
        Write,
        Read,
        Startup,
        WsLogin,
        WsOrder,
    }

    pub const REDACTED: &str = "<redacted>";

    /// The shared redaction rules (`error_corpus_redaction.json`), which
    /// `sdk-rs/harness/error-capture.mjs` also writes with.
    #[derive(Deserialize)]
    struct Rules {
        names: Vec<String>,
        suffixes: Vec<String>,
    }

    fn rules() -> &'static Rules {
        static RULES: std::sync::OnceLock<Rules> = std::sync::OnceLock::new();
        RULES.get_or_init(|| {
            serde_json::from_str(include_str!("error_corpus_redaction.json"))
                .expect("redaction rules")
        })
    }

    /// A key that names an account, a credential or an order: lowercased with
    /// `_` and `-` removed, it is a listed name or ends with a listed suffix.
    pub fn is_sensitive(key: &str) -> bool {
        let key: String = key
            .chars()
            .filter(|c| !matches!(c, '_' | '-'))
            .flat_map(char::to_lowercase)
            .collect();
        let rules = rules();
        rules.names.contains(&key)
            || rules
                .suffixes
                .iter()
                .any(|suffix| key.ends_with(suffix.as_str()))
    }

    /// Every `*.json` fixture in `dir`, sorted by file name. A missing or empty
    /// corpus panics, so a wrong or moved path can never pass a test vacuously.
    pub fn load(dir: &Path) -> Vec<(String, Fixture)> {
        let entries = std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("error corpus {}: {error}", dir.display()));
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        names.sort();
        assert!(
            !names.is_empty(),
            "error corpus {} has no fixtures",
            dir.display()
        );
        names
            .into_iter()
            .map(|path| {
                let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                let text = std::fs::read_to_string(&path).unwrap();
                let fixture = parse(&text).unwrap_or_else(|error| panic!("{name}: {error}"));
                (name, fixture)
            })
            .collect()
    }

    /// One fixture, refused unless its provenance and redaction hold.
    pub fn parse(text: &str) -> Result<Fixture, String> {
        let fixture: Fixture = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if !fixture.captured_at.get(..10).is_some_and(is_date) {
            return Err("captured_at must start with a YYYY-MM-DD date".into());
        }
        match fixture.source {
            Source::Live if fixture.doc_url.is_some() => {
                return Err("a live capture carries no doc_url".into());
            }
            Source::Docs => {
                if !fixture
                    .doc_url
                    .as_deref()
                    .is_some_and(|url| url.starts_with("https://"))
                {
                    return Err("a docs fixture needs an https doc_url".into());
                }
                let unavailable = fixture.http_status.is_some_and(|status| status >= 500)
                    || matches!(
                        fixture.expect.kind,
                        Some(
                            ErrorKind::RateLimited
                                | ErrorKind::VenueUnavailable
                                | ErrorKind::Timeout
                        )
                    );
                if !unavailable {
                    return Err("docs fixtures are only for rate limit, 5xx and maintenance".into());
                }
            }
            Source::Live => {}
        }
        if let Some(found) = unredacted(&fixture.endpoint) {
            return Err(format!("endpoint carries {found}"));
        }
        if let Some(found) = unredacted(&fixture.body) {
            return Err(format!("body carries {found}"));
        }
        Ok(fixture)
    }

    /// Every code-and-message row of `table` is backed by a recorded fixture whose
    /// body carries that code and that exact message, so the row's text comes
    /// from the venue and never from a hand-typed string (ruling on PR2b).
    pub fn assert_message_rows_recorded(
        table: &crate::classify::CodeTable,
        corpus: &[(String, Fixture)],
    ) {
        for row in table.rows {
            if let crate::classify::Key::IntMessage(code, message) = row.key {
                let recorded = corpus
                    .iter()
                    .any(|(_, fixture)| carries(&fixture.body, code, message));
                assert!(recorded, "code {code} {message:?} has no recorded fixture");
            }
        }
    }

    /// Some JSON object in `text` whose own members hold both the code (number
    /// or string) and the exact message.
    fn carries(text: &str, code: i64, message: &str) -> bool {
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'"' => index = string_end(bytes, index),
                b'{' => {
                    let end = value_end(bytes, index);
                    if object_carries(&text[index..end], code, message) {
                        return true;
                    }
                    index += 1;
                }
                _ => index += 1,
            }
        }
        false
    }

    /// The object's direct members, never those of a nested value.
    fn object_carries(object: &str, code: i64, message: &str) -> bool {
        let bytes = object.as_bytes();
        let (codes, mut has_code, mut has_message) =
            ([code.to_string(), format!("\"{code}\"")], false, false);
        let mut index = skip_space(bytes, 1);
        while bytes.get(index) == Some(&b'"') {
            let colon = skip_space(bytes, string_end(bytes, index));
            if bytes.get(colon) != Some(&b':') {
                break;
            }
            let start = skip_space(bytes, colon + 1);
            let stop = value_end(bytes, start);
            let value = &object[start..stop];
            has_code |= codes.iter().any(|token| token == value);
            has_message |= serde_json::from_str::<String>(value).is_ok_and(|text| text == message);
            index = skip_space(bytes, stop);
            if bytes.get(index) != Some(&b',') {
                break;
            }
            index = skip_space(bytes, index + 1);
        }
        has_code && has_message
    }

    fn is_date(text: &str) -> bool {
        let bytes = text.as_bytes();
        bytes.len() == 10
            && bytes.iter().enumerate().all(|(i, b)| match i {
                4 | 7 => *b == b'-',
                _ => b.is_ascii_digit(),
            })
    }

    /// A sensitive field (JSON key at any depth, including JSON inside a string,
    /// or a query parameter) with a value other than blank or [`REDACTED`], or
    /// identifying free text: 40+ hex digits, IPv4, IPv6, a UUID or a mixed-case
    /// base58 run of 32+.
    fn unredacted(text: &str) -> Option<String> {
        if let Some(key) = sensitive_json(text) {
            return Some(format!("an unredacted {key}"));
        }
        for pair in text.split(['?', '&']).skip(1) {
            if let Some((key, value)) = pair.split_once('=')
                && is_sensitive(key)
                && !value.is_empty()
                && value != REDACTED
            {
                return Some(format!("an unredacted {key}"));
            }
        }
        identifying_text(text)
    }

    /// The index just past the JSON string opening at `at`.
    fn string_end(text: &[u8], at: usize) -> usize {
        let mut index = at + 1;
        while index < text.len() && text[index] != b'"' {
            index += if text[index] == b'\\' { 2 } else { 1 };
        }
        (index + 1).min(text.len())
    }

    /// The index just past the JSON value starting at `at`.
    fn value_end(text: &[u8], at: usize) -> usize {
        match text.get(at) {
            Some(b'"') => string_end(text, at),
            Some(b'{' | b'[') => {
                let (mut depth, mut index) = (0usize, at);
                while index < text.len() {
                    match text[index] {
                        b'"' => {
                            index = string_end(text, index);
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    index += 1;
                    if depth == 0 {
                        break;
                    }
                }
                index
            }
            _ => {
                let mut index = at;
                while index < text.len() && !b" \t\r\n,}]".contains(&text[index]) {
                    index += 1;
                }
                index
            }
        }
    }

    fn skip_space(text: &[u8], mut at: usize) -> usize {
        while at < text.len() && text[at].is_ascii_whitespace() {
            at += 1;
        }
        at
    }

    /// The first sensitive key whose value is not blank: the same structural
    /// scan the JS writer redacts with, over any text and JSON nested in strings.
    fn sensitive_json(text: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let nested = |token: &str| {
            serde_json::from_str::<String>(token)
                .ok()
                .filter(|inner| inner.trim_start().starts_with(['{', '[']))
                .and_then(|inner| sensitive_json(&inner))
        };
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'"' {
                index += 1;
                continue;
            }
            let end = string_end(bytes, index);
            let token = &text[index..end];
            let colon = skip_space(bytes, end);
            if bytes.get(colon) != Some(&b':') {
                if let Some(key) = nested(token) {
                    return Some(key);
                }
                index = end;
                continue;
            }
            let key = serde_json::from_str::<String>(token).unwrap_or_default();
            let start = skip_space(bytes, colon + 1);
            let stop = value_end(bytes, start);
            let value = &text[start..stop];
            let blank = matches!(value, "\"\"" | "null") || value == format!("\"{REDACTED}\"");
            if is_sensitive(&key) && !blank {
                return Some(key);
            }
            let inner = if value.starts_with('"') {
                nested(value)
            } else if value.starts_with(['{', '[']) {
                sensitive_json(value)
            } else {
                None
            };
            if inner.is_some() {
                return inner;
            }
            index = stop.max(index + 1);
        }
        None
    }

    /// Maximal runs of characters satisfying `keep`.
    fn runs(text: &str, keep: impl Fn(char) -> bool) -> impl Iterator<Item = &str> {
        text.split(move |c: char| !keep(c))
            .filter(|run| !run.is_empty())
    }

    fn identifying_text(text: &str) -> Option<String> {
        if runs(text, |c| c.is_ascii_hexdigit()).any(|run| run.len() >= 40) {
            return Some("a 40+ digit hex run".into());
        }
        let ipv4 = |run: &str| {
            let parts: Vec<_> = run.split('.').collect();
            parts.len() == 4
                && parts.iter().all(|part| {
                    (1..=3).contains(&part.len())
                        && part.bytes().all(|b| b.is_ascii_digit())
                        && part.parse::<u16>().is_ok_and(|n| n <= 255)
                })
        };
        if runs(text, |c| c.is_ascii_digit() || c == '.').any(|run| ipv4(run.trim_matches('.'))) {
            return Some("an IPv4 address".into());
        }
        let ipv6 = |run: &str| {
            let groups: Vec<_> = run.split(':').collect();
            let filled = groups.iter().filter(|group| !group.is_empty()).count();
            groups.iter().all(|group| group.len() <= 4)
                && (groups.len() == 8 && filled == 8 || run.contains("::") && filled >= 2)
        };
        if runs(text, |c| c.is_ascii_hexdigit() || c == ':').any(ipv6) {
            return Some("an IPv6 address".into());
        }
        // Any five consecutive segments, so a hex word joined by `-` cannot hide one.
        let uuid = |run: &str| {
            let lengths: Vec<_> = run.split('-').map(str::len).collect();
            lengths.windows(5).any(|window| window == [8, 4, 4, 4, 12])
        };
        if runs(text, |c| c.is_ascii_hexdigit() || c == '-').any(uuid) {
            return Some("a UUID".into());
        }
        let base58 = |c: char| c.is_ascii_alphanumeric() && !matches!(c, '0' | 'O' | 'I' | 'l');
        let mixed = |run: &str| {
            run.len() >= 32
                && run.bytes().any(|b| b.is_ascii_digit())
                && run.bytes().any(|b| b.is_ascii_uppercase())
                && run.bytes().any(|b| b.is_ascii_lowercase())
        };
        if runs(text, |c| c.is_ascii_alphanumeric())
            .filter(|run| run.chars().all(base58))
            .any(mixed)
        {
            return Some("a base58 run".into());
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fixture(fields: &str) -> String {
            format!(
                r#"{{"captured_at":"2026-10-28T10:00:00Z","endpoint":"/api/v1/order",
                "expect":{{"kind":"insufficientBalance","outcome":"rejected","path":"write"}},{fields}}}"#
            )
        }

        #[test]
        fn a_redacted_live_capture_loads() {
            let fixture = parse(&fixture(
                r#""source":"live","http_status":400,"body":"{\"code\":-2019,\"msg\":\"Margin is insufficient.\",\"orderId\":\"<redacted>\"}""#,
            ))
            .unwrap();
            assert_eq!(fixture.source, Source::Live);
            assert_eq!(fixture.expect.kind, Some(ErrorKind::InsufficientBalance));
            assert_eq!(fixture.expect.outcome, Some(Outcome::Rejected));
            assert_eq!(fixture.expect.path, Pinned::Write);
        }

        /// Removes its directory on drop, so a `should_panic` case cleans up too.
        struct Corpus(std::path::PathBuf);
        impl std::ops::Deref for Corpus {
            type Target = Path;
            fn deref(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for Corpus {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn corpus(name: &str) -> Corpus {
            let dir =
                std::env::temp_dir().join(format!("error-corpus-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Corpus(dir)
        }

        #[test]
        fn load_reads_sorted_fixtures_and_ignores_other_files() {
            let dir = corpus("sorted");
            let live = fixture(r#""source":"live","body":"x""#);
            std::fs::write(dir.join("b-second.json"), &live).unwrap();
            std::fs::write(dir.join("a-first.json"), &live).unwrap();
            std::fs::write(dir.join("README.md"), "notes").unwrap();
            let names: Vec<_> = load(&dir).into_iter().map(|(name, _)| name).collect();
            assert_eq!(names, ["a-first", "b-second"]);
            std::fs::remove_dir_all(&*dir).unwrap();
        }

        #[test]
        #[should_panic(expected = "os error")]
        fn a_missing_corpus_directory_panics() {
            load(Path::new("/nonexistent/tests/fixtures/errors"));
        }

        #[test]
        #[should_panic(expected = "has no fixtures")]
        fn an_empty_corpus_panics() {
            let dir = corpus("empty");
            std::fs::write(dir.join("README.md"), "notes").unwrap();
            load(&dir);
        }

        #[test]
        fn message_rows_need_a_recording_of_their_exact_text() {
            use crate::classify::{CodeTable, Key, Row, Verdict};
            const TABLE: CodeTable = CodeTable {
                rows: &[Row {
                    key: Key::IntMessage(
                        -2010,
                        "Account has insufficient balance for requested action.",
                    ),
                    verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
                    only: None,
                }],
                success: &[],
                unlisted: Verdict::Unknown(None),
                status: &[],
            };
            let recorded = |body: &str| {
                let text = fixture(&format!(
                    r#""source":"live","body":{}"#,
                    serde_json::to_string(body).unwrap()
                ));
                vec![("case".to_owned(), parse(&text).unwrap())]
            };
            assert_message_rows_recorded(
                &TABLE,
                &recorded(
                    r#"{"code":-2010,"msg":"Account has insufficient balance for requested action."}"#,
                ),
            );
            let reworded = std::panic::catch_unwind(|| {
                assert_message_rows_recorded(
                    &TABLE,
                    &recorded(r#"{"code":-2010,"msg":"Account has insufficient balance."}"#),
                )
            });
            assert!(
                reworded.is_err(),
                "a different wording is no recording of the row"
            );
            let other_code = std::panic::catch_unwind(|| {
                assert_message_rows_recorded(
                    &TABLE,
                    &recorded(
                        r#"{"code":-2011,"msg":"Account has insufficient balance for requested action."}"#,
                    ),
                )
            });
            assert!(other_code.is_err(), "the text must come with its own code");
        }

        #[test]
        fn provenance_is_enforced() {
            let docs = |status: u16, url: &str| {
                parse(&fixture(&format!(
                    r#""source":"docs","http_status":{status},"body":"busy"{url}"#
                )))
            };
            assert!(docs(503, r#","doc_url":"https://venue.example/errors""#).is_ok());
            assert!(docs(503, "").unwrap_err().contains("doc_url"));
            assert!(
                docs(400, r#","doc_url":"https://venue.example/errors""#)
                    .unwrap_err()
                    .contains("only for rate limit")
            );
            let live_with_url =
                fixture(r#""source":"live","body":"x","doc_url":"https://venue.example/errors""#);
            assert!(parse(&live_with_url).unwrap_err().contains("no doc_url"));
            let undated =
                fixture(r#""source":"live","body":"x""#).replace("2026-10-28", "yesterday!");
            assert!(parse(&undated).unwrap_err().contains("captured_at"));
            assert!(parse(&fixture(r#""source":"live","body":"x","note":1"#)).is_err());
        }

        /// The shared vectors the JS writer is also tested against: every raw
        /// text is refused, its redacted form and every keep text pass.
        #[test]
        fn the_loader_agrees_with_the_writer_on_the_shared_vectors() {
            #[derive(Deserialize)]
            struct Vector {
                raw: String,
                redacted: String,
            }
            #[derive(Deserialize)]
            struct Vectors {
                redact: Vec<Vector>,
                keep: Vec<String>,
            }
            #[derive(Deserialize)]
            struct File {
                vectors: Vectors,
            }
            let file: File =
                serde_json::from_str(include_str!("error_corpus_redaction.json")).unwrap();
            for Vector { raw, redacted } in &file.vectors.redact {
                assert!(unredacted(raw).is_some(), "not refused: {raw}");
                assert_eq!(unredacted(redacted), None, "{redacted}");
            }
            for keep in &file.vectors.keep {
                assert_eq!(unredacted(keep), None, "{keep}");
            }
            assert!(identifying_text("Your IP 203.0.113.7.").is_some());
            assert!(is_sensitive("sub_account_id") && is_sensitive("orderLinkId"));
            assert!(!is_sensitive("sCode") && !is_sensitive("code") && !is_sensitive("msg"));
        }

        #[test]
        fn unredacted_material_is_refused() {
            let body = |body: &str| parse(&fixture(&format!(r#""source":"live","body":{body}"#)));
            assert!(
                body(r#""{\"data\":[{\"ordId\":\"6129383\"}]}""#)
                    .unwrap_err()
                    .contains("ordId")
            );
            assert!(
                body(r#""{\"apiKey\":\"abc\"}""#)
                    .unwrap_err()
                    .contains("apiKey")
            );
            assert!(body(r#""{\"apiKey\":\"<redacted>\",\"uid\":null}""#).is_ok());
            let hex = format!(r#""sig {}""#, "a".repeat(40));
            assert!(body(&hex).unwrap_err().contains("hex run"));
            let query = fixture(r#""source":"live","body":"x""#).replace(
                "/api/v1/order",
                "/api/v1/order?symbol=BTC&signature=deadbeef",
            );
            assert!(parse(&query).unwrap_err().contains("signature"));
        }
    }
}

/// Signs through `inner` until `refuse` is set, then refuses every signature:
/// a first write releases, and a later resend is refused before release.
pub struct RefusingSigner {
    pub inner: std::sync::Arc<dyn crate::signing::Signer>,
    pub refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl RefusingSigner {
    fn refusing(&self) -> bool {
        self.refuse.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::signing::Signer for RefusingSigner {
    // A refusal is always ready; otherwise the inner signer's dispatch mode holds.
    fn immediate(&self) -> bool {
        self.inner.immediate()
    }
    fn sign(&self, request: crate::signing::SignRequest) -> crate::signing::SignFuture {
        if self.refusing() {
            Box::pin(std::future::ready(Err(crate::signing::SignError::Refused)))
        } else {
            self.inner.sign(request)
        }
    }
    fn sign_ready(
        &self,
        request: &crate::signing::SignRequest,
    ) -> Option<Result<crate::signing::SignResult, crate::signing::SignError>> {
        if self.refusing() {
            Some(Err(crate::signing::SignError::Refused))
        } else {
            self.inner.sign_ready(request)
        }
    }
    fn can_sign(
        &self,
        key: &crate::signing::KeyRef,
        algorithm: crate::signing::Algorithm,
    ) -> crate::signing::Capability {
        self.inner.can_sign(key, algorithm)
    }
}

/// Every `order.outcome_unknown` event among `actions`, whoever authored it.
pub fn outcome_unknown_events(actions: &[Action]) -> Vec<&crate::LogEvent> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(crate::Notice::Event(event))
                if event.code == "order.outcome_unknown" =>
            {
                Some(event)
            }
            _ => None,
        })
        .collect()
}

/// A host send authority as a host keeps one (TEAL-872): revocation refuses while a guard the
/// engine took is held, so it lands wholly before or after each commitment.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
pub struct Revocable(std::sync::Arc<std::sync::Mutex<(bool, usize)>>);

#[cfg(not(target_arch = "wasm32"))]
struct RevocableGuard(Revocable);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RevocableGuard {
    fn drop(&mut self) {
        (self.0).0.lock().unwrap().1 -= 1;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Revocable {
    pub fn authority(&self) -> crate::CommandAuthority {
        let revocable = self.clone();
        std::sync::Arc::new(move || {
            let mut state = revocable.0.lock().unwrap();
            if state.0 {
                return None;
            }
            state.1 += 1;
            Some(Box::new(RevocableGuard(revocable.clone())) as crate::AuthorityGuard)
        })
    }

    /// Revokes unless a guard is held; whether it did.
    pub fn revoke(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.1 > 0 {
            return false;
        }
        state.0 = true;
        true
    }

    /// Guards the engine holds now.
    pub fn held(&self) -> usize {
        self.0.lock().unwrap().1
    }
}

/// What `ladder` saw of one placement.
pub struct Ladder {
    /// When each order request left.
    pub sent: Vec<f64>,
    /// The orders reported placed, or the command's failure.
    pub result: Result<usize, crate::VenueError>,
}
impl Ladder {
    /// The orders reported placed; a failed placement panics with its reason.
    pub fn placed(&self) -> usize {
        match &self.result {
            Ok(placed) => *placed,
            Err(error) => panic!("after {} sent: {}", self.sent.len(), error.message),
        }
    }
    /// The most orders sent in any `window_ms`.
    pub fn most_in(&self, window_ms: f64) -> usize {
        (self.sent.iter().enumerate())
            .map(|(first, start)| {
                (self.sent[first..].iter())
                    .take_while(|at| **at < start + window_ms)
                    .count()
            })
            .max()
            .unwrap_or(0)
    }
}

/// The placement `ladder` and `interrupted` drive.
pub const LADDER: crate::CommandId = 9_001;

/// What `interrupted` saw.
#[derive(Default)]
pub struct Interrupted {
    /// Each answered request: when it left, its method, URL and body.
    pub sent: Vec<(f64, String)>,
    /// How each command ended, and when.
    pub ended: Vec<(crate::CommandId, f64, Result<String, crate::VenueError>)>,
    /// The most requests that waited for an answer together.
    pub at_once: usize,
}
impl Interrupted {
    /// When the first request whose method, URL or body holds `part` left.
    pub fn at(&self, part: &str) -> f64 {
        let found = self.sent.iter().find(|(_, sent)| sent.contains(part));
        found
            .unwrap_or_else(|| panic!("{part} was never sent: {:?}", self.ended))
            .0
    }
    pub fn count(&self, part: &str) -> usize {
        let holds = |sent: &&(f64, String)| sent.1.contains(part);
        self.sent.iter().filter(holds).count()
    }
    pub fn result(&self, command: crate::CommandId) -> &Result<String, crate::VenueError> {
        let ended = self.ended.iter().find(|(id, ..)| *id == command);
        &ended.unwrap_or_else(|| panic!("{command} never ended")).2
    }
    /// Panics unless a request holding `part` followed the first `count` requests within 5 ms.
    pub fn follows_at_once(&self, count: usize, part: &str) {
        let waited = self.at(part) - self.sent[count - 1].0;
        assert!((0. ..=5.).contains(&waited), "{part} waited {waited} ms");
    }
    /// Panics unless a close of two positions (requests holding `part`) that came after the first
    /// `count` requests went at once, and no order of the ladder went between its two.
    pub fn close_goes_first(&self, count: usize, part: &str) {
        self.follows_at_once(count, part);
        let holds = |sent: &(f64, String)| sent.1.contains(part);
        let first = self.sent.iter().position(holds).unwrap();
        assert_eq!(self.count(part), 2);
        assert!(holds(&self.sent[first + 1]), "{:?}", self.sent[first + 1]);
    }
    /// Panics with the reason unless `command` succeeded.
    pub fn succeeded(&self, command: crate::CommandId) {
        if let Err(error) = self.result(command) {
            panic!("{command} failed: {error:?} {}", error.message);
        }
    }
    /// The ids a part-sent placement reports placed, and its words.
    pub fn stopped(&self, command: crate::CommandId) -> (usize, &str) {
        let error = self.result(command).as_ref().expect_err("it was stopped");
        let placed = error.partial.as_ref().map_or(0, |p| p.order_ids.len());
        (placed, &error.message)
    }
}

/// Places `orders` as `LADDER` at `now` and gives the engine each of `commands` while the request
/// that is its number is unanswered, or, `between` two orders, once it is answered and the next
/// order waits for its turn. Answers come 1 ms after a request, as `answer` gives them;
/// a request it gives nothing for is not counted and stays unanswered. Runs until all have ended.
pub fn interrupted<V: Venue>(
    engine: &mut Engine<V>,
    mut now: f64,
    orders: Vec<crate::model::PlaceOrderOpts>,
    mut commands: Vec<(usize, Command)>,
    between: bool,
    mut answer: impl FnMut(&HttpRequest, usize) -> Option<String>,
) -> Interrupted {
    let mut seen = Interrupted::default();
    let mut timers: Vec<(crate::TimerId, f64)> = Vec::new();
    let mut routes = Routes::new();
    let mut replies = std::collections::VecDeque::new();
    let place = Command::PlaceOrders {
        command: LADDER,
        orders,
    };
    let mut open = vec![LADDER];
    open.extend(commands.iter().filter_map(|(_, c)| c.completion_id()));
    engine.space_orders(true);
    let limit = now + 3_600_000.;
    engine.handle(now, Event::Command(place));
    loop {
        assert!(now < limit, "{open:?} never ended: {:?}", seen.ended);
        for action in spaced_actions(engine, now, &mut routes) {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    timers.retain(|(held, _)| *held != timer);
                    timers.push((timer, at_ms));
                }
                Action::ClearTimer { timer } => timers.retain(|(held, _)| *held != timer),
                Action::Http(request) | Action::BoundedHttp { request, .. } => {
                    if let Some(body) = answer(&request, seen.sent.len()) {
                        let sent = request.body.as_deref().unwrap_or_default();
                        let line = format!("{:?} {} {sent}", request.method, request.url);
                        seen.sent.push((now, line));
                        replies.push_back((request.id, body));
                        seen.at_once = seen.at_once.max(replies.len());
                    }
                }
                Action::Notice(crate::Notice::CommandDone { command, result }) => {
                    open.retain(|id| *id != command);
                    seen.ended.push((command, now, Ok(result)));
                }
                Action::Notice(crate::Notice::CommandFailed { command, error }) => {
                    open.retain(|id| *id != command);
                    seen.ended.push((command, now, Err(error)));
                }
                _ => {}
            }
        }
        if open.is_empty() {
            return seen;
        }
        if !(between && !replies.is_empty())
            && commands
                .first()
                .is_some_and(|(at, _)| *at <= seen.sent.len())
        {
            let (_, command) = commands.remove(0);
            engine.handle(now, Event::Command(command));
        } else if let Some((request, body)) = replies.pop_front() {
            now += 1.;
            let response = crate::Response {
                status: 200,
                headers: "",
                body: &body,
            };
            engine.handle(now, Event::HttpResponse { request, response });
        } else {
            let next = (timers.iter().enumerate())
                .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map(|(index, _)| index)
                .unwrap_or_else(|| panic!("{open:?} stalled: {:?}", seen.ended));
            let (timer, at) = timers.swap_remove(next);
            now = now.max(at);
            engine.handle(now, Event::TimerFired { timer });
        }
    }
}

/// `interrupted` with nothing in its way: one order at a time.
pub fn ladder<V: Venue>(
    engine: &mut Engine<V>,
    now: f64,
    orders: Vec<crate::model::PlaceOrderOpts>,
    answer: impl FnMut(&HttpRequest, usize) -> Option<String>,
) -> Ladder {
    let mut seen = interrupted(engine, now, orders, Vec::new(), false, answer);
    assert!(seen.at_once <= 1, "one at a time");
    let (.., result) = seen.ended.pop().expect("the placement ended");
    let count = |ids: String| {
        let ids: Vec<serde::de::IgnoredAny> = serde_json::from_str(&ids).unwrap();
        ids.len()
    };
    Ladder {
        sent: seen.sent.into_iter().map(|(at, _)| at).collect(),
        result: result.map(count),
    }
}

/// What `behind_unanswered` saw: each write that got no answer, and when it left.
#[derive(Debug, Default)]
pub struct Behind {
    /// The writes of the first command, sent before the second one came.
    pub first: Vec<String>,
    /// Every later write, with the milliseconds since the second command came.
    pub later: Vec<(f64, String)>,
    /// How each command ended, in the same milliseconds.
    pub ended: Vec<(crate::CommandId, f64, Result<String, crate::VenueError>)>,
}
/// The longest a venue spaces two writes apart (Bybit), which is no wait for an answer.
const WRITE_GAP_MS: f64 = 200.;

/// How long a host waits for an answer where the request names no time itself.
const HOST_TIMEOUT_MS: u32 = 20_000;

/// Gives the engine `first` and, 100 ms later, `second`. A request `answer` gives a body for is
/// answered at once; any other stays unanswered until the engine or, where the venue leaves that
/// to it, the host gives up. Runs for five minutes of engine time.
pub fn behind_unanswered<V: Venue>(
    engine: &mut Engine<V>,
    start: f64,
    first: Command,
    second: Command,
    mut answer: impl FnMut(&HttpRequest) -> Option<String>,
) -> Behind {
    let mut seen = Behind::default();
    let mut timers: Vec<(crate::TimerId, f64)> = engine.execution_timer().into_iter().collect();
    let mut hanging: Vec<(crate::RequestId, f64)> = Vec::new();
    let pressed = start + 100.;
    let (mut now, mut second) = (start, Some(second));
    // A venue that releases its writes in order keeps a route until its turn comes.
    let mut routes = Routes::new();
    engine.space_orders(false);
    engine.handle(now, Event::Command(first));
    loop {
        let mut replies = Vec::new();
        for action in routed_actions(engine, now, &mut routes) {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    timers.retain(|(held, _)| *held != timer);
                    timers.push((timer, at_ms));
                }
                Action::ClearTimer { timer } => timers.retain(|(held, _)| *held != timer),
                Action::Http(request) | Action::BoundedHttp { request, .. } => {
                    if let Some(body) = answer(&request) {
                        replies.push((request.id, body));
                        continue;
                    }
                    let timeout = f64::from(request.timeout_ms.unwrap_or(HOST_TIMEOUT_MS));
                    hanging.push((request.id, now + timeout));
                    let sent = request.body.as_deref().unwrap_or_default();
                    let line = format!("{:?} {} {sent}", request.method, request.url);
                    match second {
                        Some(_) => seen.first.push(line),
                        None => seen.later.push((now - pressed, line)),
                    }
                }
                Action::Notice(crate::Notice::CommandDone { command, result }) => {
                    seen.ended.push((command, now - pressed, Ok(result)));
                }
                Action::Notice(crate::Notice::CommandFailed { command, error }) => {
                    seen.ended.push((command, now - pressed, Err(error)));
                }
                _ => {}
            }
        }
        if !replies.is_empty() {
            for (request, body) in replies {
                let response = crate::Response {
                    status: 200,
                    headers: "",
                    body: &body,
                };
                engine.handle(now, Event::HttpResponse { request, response });
            }
            continue;
        }
        let next = (timers.iter().enumerate())
            .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            .map(|(index, (_, at))| (index, *at));
        // At the same instant the engine's own timer goes first, as it does on a host.
        let gives_up = (hanging.first().copied())
            .filter(|(_, at)| *at < pressed + 300_000. && next.is_none_or(|(_, due)| *at < due));
        if let Some((request, at)) = gives_up
            && (second.is_none() || at < pressed)
        {
            hanging.remove(0);
            now = now.max(at);
            let error = "HTTP request timed out";
            engine.handle(now, Event::HttpFailed { request, error });
            continue;
        }
        if second.is_some() && next.is_none_or(|(_, at)| at >= pressed) {
            now = pressed;
            engine.handle(now, Event::Command(second.take().expect("given once")));
            continue;
        }
        match next {
            Some((index, at)) if at < pressed + 300_000. => {
                let (timer, _) = timers.swap_remove(index);
                now = now.max(at);
                engine.handle(now, Event::TimerFired { timer });
            }
            _ => return seen,
        }
    }
}

/// One coin of an account that must be able to get out: what `getting_out` trades.
#[derive(Clone, Copy, Debug)]
pub struct Held<'a> {
    pub symbol: &'a str,
    /// The size of its long position and of its resting entry.
    pub size: f64,
    pub price: f64,
    /// The ID its resting entry has on the venue.
    pub resting: &'a str,
}
impl Held<'_> {
    pub fn opts(&self, side: crate::model::OrderSide) -> crate::model::PlaceOrderOpts {
        crate::model::PlaceOrderOpts {
            symbol: self.symbol.into(),
            kind: crate::model::OrderType::Limit,
            side,
            amount: self.size,
            price: Some(self.price),
            trigger_price: None,
            stop_loss: None,
            take_profit: None,
            reduce_only: None,
            time_in_force: None,
            trigger_type: None,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: None,
            close: None,
            stp_mode: None,
            implied_volatility: None,
            max_slippage_pct: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            attached_stop_scope: None,
            replaces_order_id: None,
        }
    }
    /// A long position and a resting entry on this coin, as a full account read leaves them.
    pub fn seed(&self, store: &mut crate::Store) {
        use crate::model::{MarginType, Order, OrderSide, OrderStatus, OrderType, Position};
        let mut positions = store.positions().to_vec();
        positions.retain(|held| held.symbol != self.symbol);
        positions.push(Position {
            id: format!("{}_long", self.symbol),
            symbol: self.symbol.into(),
            side: crate::model::PositionSide::Long,
            entry_price: self.price,
            notional: self.size * self.price,
            leverage: 10.,
            margin_type: Some(MarginType::Cross),
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts: self.size,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        });
        store.set_positions(positions);
        store.upsert_order(Order {
            id: self.resting.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: self.symbol.into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: self.price,
            amount: self.size,
            filled: 0.,
            remaining: self.size,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 1.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        });
    }
    /// Every way out of this coin, as commands numbered 2.
    pub fn ways_out(&self) -> [(&'static str, Command); 4] {
        use crate::model::{OrderSide::Sell, OrderType};
        let close = crate::model::PlaceOrderOpts {
            kind: OrderType::Market,
            price: None,
            reduce_only: Some(true),
            ..self.opts(Sell)
        };
        let stop = crate::model::PlaceOrderOpts {
            kind: OrderType::StopLoss,
            price: Some(self.price * 0.9),
            trigger_price: Some(self.price * 0.9),
            reduce_only: Some(true),
            ..self.opts(Sell)
        };
        let place = |order| Command::PlaceOrders {
            command: 2,
            orders: vec![order],
        };
        let cancel = Command::CancelOrders {
            command: 2,
            ids: vec![self.resting.into()],
        };
        let all = Command::CancelSymbolOrders {
            command: 2,
            symbol: self.symbol.into(),
        };
        [
            ("close", place(close)),
            ("stop", place(stop)),
            ("cancel", cancel),
            ("cancel all", all),
        ]
    }
}

/// Lists the second coin as a copy of the first, where the fixture lists only one.
fn list_second_coin(store: &mut crate::Store, [first, second]: [Held<'_>; 2]) {
    if store.market(second.symbol).is_some() {
        return;
    }
    let renamed = |id: &str| match id.contains("ETH") {
        true => id.replace("ETH", "BTC"),
        false => id.replace("XBT", "ETH").replace("BTC", "ETH"),
    };
    let mut markets = store.markets().to_vec();
    let mut market = store.market(first.symbol).expect("the first coin").clone();
    (market.id, market.base) = (renamed(&market.id), "ETH".into());
    market.symbol = second.symbol.into();
    markets.push(market);
    store.set_markets(markets);
    let mut tickers = store.tickers().to_vec();
    if let Some(mut ticker) = store.ticker(first.symbol).cloned() {
        (ticker.id, ticker.symbol) = (renamed(&ticker.id), second.symbol.into());
        tickers.push(ticker);
        store.set_tickers(tickers);
        store.observe_ticker_fields(second.symbol, (1 << 2) | (1 << 3) | (1 << 4));
    }
}

/// Every way out of both coins, each behind an opening on the first that is never answered.
pub fn getting_out<V: Venue>(
    coins: [Held<'_>; 2],
    mut ready: impl FnMut() -> (Engine<V>, f64),
    mut answer: impl FnMut(&HttpRequest) -> Option<String>,
) -> Vec<(String, Behind)> {
    let mut seen = Vec::new();
    for coin in coins {
        for (way, command) in coin.ways_out() {
            let (mut engine, now) = ready();
            list_second_coin(engine.store_mut(), coins);
            for held in coins {
                held.seed(engine.store_mut());
            }
            prepared_actions(&mut engine, now);
            let opening = Command::PlaceOrders {
                command: 1,
                orders: vec![coins[0].opts(crate::model::OrderSide::Buy)],
            };
            let behind = behind_unanswered(&mut engine, now, opening, command, &mut answer);
            seen.push((format!("{way} {}", coin.symbol), behind));
        }
    }
    seen
}

/// Every one of those ways out leaves as soon as it is asked for, while the opening is unanswered.
/// A failure shows the timeline of each run that waited.
pub fn assert_gets_out(seen: &[(String, Behind)]) {
    let cut = |text: &str| text.chars().take(230).collect::<String>();
    let mut waited = String::new();
    for (name, behind) in seen {
        let at_once = (behind.later.first()).is_some_and(|(at, _)| *at <= WRITE_GAP_MS);
        let opening_out = !behind.first.is_empty()
            && !(behind.ended.iter()).any(|(command, at, _)| *command == 1 && *at <= 0.);
        if at_once && opening_out {
            continue;
        }
        waited += &format!("\n{name}, behind {} unanswered", behind.first.len());
        for (at, line) in behind.later.iter().take(4) {
            waited += &format!("\n   +{at} {}", cut(line));
        }
        for (command, at, result) in &behind.ended {
            let result = result.as_ref().map_err(|e| (e.outcome, &e.message));
            waited += &format!("\n   ended {command} +{at} {}", cut(&format!("{result:?}")));
        }
    }
    assert!(waited.is_empty(), "these waited:{waited}");
}

/// Drops a private socket and answers what the venue does next, until its currency balances are
/// current again. Only a read that `is_balance` names may make them so. `answer` gives a
/// response body, `None` leaving the request open; `says` is what the venue's server sends
/// back on a private socket for each text it gets, and for "" once the socket opens.
pub fn balances_are_read_again_after_a_reconnect<V: Venue>(
    engine: &mut Engine<V>,
    mut now: f64,
    private: SocketId,
    is_balance: impl Fn(&HttpRequest) -> bool,
    says: impl Fn(&str) -> Option<String>,
    answer: impl Fn(&HttpRequest) -> Option<String>,
) {
    assert!(engine.store().currency_balances_current(), "at the start");
    engine.handle(
        now,
        crate::Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    let mut timers: Vec<(f64, TimerId)> = Vec::new();
    let mut open = None;
    for _ in 0..500 {
        let actions = prepared_actions(engine, now);
        let quiet = actions.is_empty();
        for action in actions {
            assert!(!engine.store().currency_balances_current(), "{action:?}");
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((at_ms, timer)),
                Action::ClearTimer { timer } => timers.retain(|(_, known)| *known != timer),
                Action::WsConnect {
                    socket,
                    channel: Some(crate::SocketChannel::Private),
                    ..
                } => {
                    engine.handle(now, crate::Event::WsOpened { socket });
                    open = Some(socket);
                    if let Some(text) = says("") {
                        let text = &text;
                        engine.handle(now, crate::Event::WsMessage { socket, text });
                    }
                }
                Action::WsSend { socket, text } if open == Some(socket) => {
                    if let Some(text) = says(&text) {
                        let text = &text;
                        engine.handle(now, crate::Event::WsMessage { socket, text });
                    }
                }
                Action::Http(request) => {
                    let Some(body) = answer(&request) else {
                        continue;
                    };
                    let response = Response {
                        status: 200,
                        headers: "",
                        body: &body,
                    };
                    engine.handle(
                        now,
                        crate::Event::HttpResponse {
                            request: request.id,
                            response,
                        },
                    );
                    if engine.store().currency_balances_current() {
                        assert!(is_balance(&request), "{}", request.url);
                        return;
                    }
                }
                _ => {}
            }
        }
        timers.sort_by(|a, b| a.0.total_cmp(&b.0));
        if quiet && !timers.is_empty() {
            let (at, timer) = timers.remove(0);
            now = now.max(at);
            engine.handle(now, crate::Event::TimerFired { timer });
        }
    }
    panic!("the venue never read its balances again");
}
