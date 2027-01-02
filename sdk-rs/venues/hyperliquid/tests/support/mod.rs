// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#![allow(dead_code)]

use safe_cex_engine::{Action, Engine, Event, HttpRequest, Response, SocketId};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
pub const META: &str = r#"[{"universe":[{"name":"BTC","szDecimals":5,"maxLeverage":50},{"name":"ETH","szDecimals":4,"maxLeverage":50}]},[{"midPx":"100","markPx":"100","oraclePx":"100","prevDayPx":"90"},{"midPx":"200","markPx":"200","oraclePx":"200"}]]"#;
pub const HIP3_META: &str = r#"[{"universe":[{"name":"xyz:FOO","szDecimals":2,"maxLeverage":10,"marginMode":"strictIsolated"}]},[{"midPx":"50","markPx":"50","oraclePx":"50"}]]"#;
pub const STATE: &str = r#"{"assetPositions":[{"position":{"coin":"BTC","szi":"2","entryPx":"100","positionValue":"200","unrealizedPnl":"0","liquidationPx":"50","marginUsed":"20","leverage":{"type":"cross","value":10}}}],"marginSummary":{"accountValue":"1000","totalMarginUsed":"20"},"time":1000}"#;
thread_local! {
    static LISTED: std::cell::RefCell<std::collections::HashMap<String, u64>> = Default::default();
}
/// Keeps the order ID behind every client ID the venue has told this test.
fn note_listed(value: &serde_json::Value) {
    if let (Some(cloid), Some(oid)) = (value["cloid"].as_str(), value["oid"].as_u64()) {
        LISTED.with_borrow_mut(|listed| listed.insert(cloid.to_owned(), oid));
    }
    match value {
        serde_json::Value::Array(rows) => rows.iter().for_each(note_listed),
        serde_json::Value::Object(fields) => fields.values().for_each(note_listed),
        _ => {}
    }
}
/// The order IDs of the orders a cancel names, by client ID where they have one (TEAL-1596).
pub fn cancelled_oids(action: &serde_json::Value) -> Vec<u64> {
    let by_cloid = action["type"] == "cancelByCloid";
    assert!(by_cloid || action["type"] == "cancel", "{action}");
    let oid = |row: &serde_json::Value| match by_cloid {
        true => LISTED.with_borrow(|listed| listed[row["cloid"].as_str().unwrap()]),
        false => row["o"].as_u64().unwrap(),
    };
    (action["cancels"].as_array().unwrap().iter().map(oid)).collect()
}
pub fn reply(e: &mut Engine<Hyperliquid>, r: &HttpRequest, status: u16, body: &str) {
    note_listed(&serde_json::from_str(body).unwrap_or_default());
    let now = safe_cex_engine::test_support::dispatch_now(e).max(1000.0);
    e.handle(
        now,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    // An open plain limit's status is followed by the open-orders listing (TEAL-1185).
    if r.body.is_some()
        && kind(r) == "orderStatus"
        && status == 200
        && let Ok(answer) = serde_json::from_str::<serde_json::Value>(body)
        && answer["order"]["status"] == "open"
        && answer["order"]["order"]["isTrigger"] != true
    {
        let row = &answer["order"]["order"];
        let size = |key: &str| row[key].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.);
        answer_listing(e, &row["oid"].to_string(), size("origSz"), size("sz"));
    }
}
/// `userRole` of the tests' signer: an API wallet of the tests' main wallet.
#[allow(dead_code)]
pub const OWNER: &str =
    r#"{"role":"agent","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325"}}"#;
pub fn kind(r: &HttpRequest) -> String {
    serde_json::from_str::<serde_json::Value>(r.body.as_deref().unwrap()).unwrap()["type"]
        .as_str()
        .unwrap_or("")
        .into()
}
pub fn ready(mode: &str) -> (Engine<Hyperliquid>, SocketId) {
    ready_with_dex(mode, false)
}
pub fn ready_with_dex(mode: &str, hip: bool) -> (Engine<Hyperliquid>, SocketId) {
    ready_custom(mode, hip, None, "30")
}
pub fn ready_custom(
    mode: &str,
    hip: bool,
    builder: Option<safe_cex_venue_hyperliquid::Builder>,
    approval: &str,
) -> (Engine<Hyperliquid>, SocketId) {
    ready_identity(mode, hip, builder, approval, None)
}
pub fn ready_identity(
    mode: &str,
    hip: bool,
    builder: Option<safe_cex_venue_hyperliquid::Builder>,
    approval: &str,
    vault: Option<String>,
) -> (Engine<Hyperliquid>, SocketId) {
    let (engine, socket, _) = ready_identity_policy(
        mode,
        hip,
        builder,
        approval,
        vault,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: HIP3_META,
            hold_orders: None,
            dexes: &["xyz"],
        },
    );
    (engine, socket)
}
pub fn ready_with_policy(
    mode: &str,
    policy: safe_cex_engine::PublicFeedPolicy,
) -> (Engine<Hyperliquid>, SocketId, Vec<String>) {
    let (engine, socket, subscriptions) = ready_identity_policy(
        mode,
        true,
        None,
        "30",
        None,
        policy,
        Hip3 {
            perps: META,
            meta: HIP3_META,
            hold_orders: None,
            dexes: &["xyz"],
        },
    );
    (engine, socket, subscriptions.0)
}
pub fn ready_with_hip3_meta(hip_meta: &str) -> (Engine<Hyperliquid>, SocketId) {
    let (engine, socket, _) = ready_identity_policy(
        "disabled",
        true,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: hip_meta,
            hold_orders: None,
            dexes: &["xyz"],
        },
    );
    (engine, socket)
}
/// An account on a Hyperliquid that lists the perps in `perps`.
pub fn ready_with_perps(perps: &str) -> (Engine<Hyperliquid>, SocketId) {
    let (engine, socket, _) = ready_identity_policy(
        "disabled",
        false,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps,
            meta: HIP3_META,
            hold_orders: None,
            dexes: &["xyz"],
        },
    );
    (engine, socket)
}
/// An account on a Hyperliquid with these builder exchanges, each listing `<dex>:FOO`.
pub fn ready_with_builder_exchanges(dexes: &[&str]) -> (Engine<Hyperliquid>, SocketId) {
    let (engine, socket, _) = ready_identity_policy(
        "disabled",
        true,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: HIP3_META,
            hold_orders: None,
            dexes,
        },
    );
    (engine, socket)
}
/// A HIP-3 account at startup, with `dex`'s open-orders read left unanswered.
pub fn ready_holding_dex_orders(dex: &str) -> (Engine<Hyperliquid>, SocketId, Vec<HttpRequest>) {
    let (engine, socket, (_, held)) = ready_identity_policy(
        "disabled",
        true,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: HIP3_META,
            hold_orders: Some(dex),
            dexes: &["xyz"],
        },
    );
    (engine, socket, held)
}
/// A HIP-3 account whose first `xyz` catalogue read was unusable, and that
/// catalogue's pending retry timer: firing it rediscovers the market list.
pub fn ready_with_dex_catalogue_retry() -> (Engine<Hyperliquid>, SocketId, safe_cex_engine::TimerId)
{
    let (engine, socket, _, timers) = ready_identity_timers(
        "disabled",
        true,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: "{}",
            hold_orders: None,
            dexes: &["xyz"],
        },
        false,
    );
    // The jittered startup backoff (~1 s) is the earliest timer armed.
    let retry = timers.iter().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
    (engine, socket, retry.0)
}
/// The HIP-3 dex's metadata, and a dex whose open-orders read is held back.
struct Hip3<'a> {
    /// The metadata of Hyperliquid's own perps.
    perps: &'a str,
    meta: &'a str,
    hold_orders: Option<&'a str>,
    /// Every builder exchange; each lists `meta` under its own name.
    dexes: &'a [&'a str],
}

fn ready_identity_policy(
    mode: &str,
    hip: bool,
    builder: Option<safe_cex_venue_hyperliquid::Builder>,
    approval: &str,
    vault: Option<String>,
    policy: safe_cex_engine::PublicFeedPolicy,
    hip3: Hip3<'_>,
) -> (
    Engine<Hyperliquid>,
    SocketId,
    (Vec<String>, Vec<HttpRequest>),
) {
    let (engine, socket, reads, _) =
        ready_identity_timers(mode, hip, builder, approval, vault, policy, hip3, false);
    (engine, socket, reads)
}
/// A started perp account built builder-fee exempt; its startup must never read `maxBuilderFee`.
pub fn ready_builder_fee_exempt() -> (Engine<Hyperliquid>, SocketId) {
    let (engine, socket, _, _) = ready_identity_timers(
        "disabled",
        false,
        None,
        "30",
        None,
        safe_cex_engine::PublicFeedPolicy::Direct,
        Hip3 {
            perps: META,
            meta: HIP3_META,
            hold_orders: None,
            dexes: &["xyz"],
        },
        true,
    );
    (engine, socket)
}
/// `ready_identity_policy`, plus the timers armed after the start instant, unfired.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn ready_identity_timers(
    mode: &str,
    hip: bool,
    builder: Option<safe_cex_venue_hyperliquid::Builder>,
    approval: &str,
    vault: Option<String>,
    policy: safe_cex_engine::PublicFeedPolicy,
    hip3: Hip3<'_>,
    skip_builder_fee: bool,
) -> (
    Engine<Hyperliquid>,
    SocketId,
    (Vec<String>, Vec<HttpRequest>),
    Vec<(safe_cex_engine::TimerId, f64)>,
) {
    let Hip3 {
        perps,
        meta: hip_meta,
        hold_orders,
        dexes,
    } = hip3;
    let listed = serde_json::to_string(
        &std::iter::once(serde_json::Value::Null)
            .chain(dexes.iter().map(|name| serde_json::json!({ "name": name })))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let secret = test_agent_secret(TEST_SECRET);
    let (signer, identities) = agent(&secret);
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(Options {
        key: Some(safe_cex_crypto::ethereum::private_key_address(&secret).unwrap()),
        credentials: identities.primary.clone(),
        application_id: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
        builder,
        vault,
        skip_builder_fee,
        ..Options::default()
    }));
    e.set_signer(Some(signer)).unwrap();
    e.set_identities(identities).unwrap();
    e.initialize_address_nonce(999.0).unwrap();
    assert!(e.address_nonce_setup_ready());
    e.set_public_feed_policy(policy).unwrap();
    e.start(1000.0);
    let mut socket = None;
    let mut subscriptions = Vec::new();
    let mut held = Vec::new();
    let mut timers = Vec::new();
    for _ in 0..20 + 10 * dexes.len() {
        let actions = prepared_now(&mut e).into_iter().collect::<Vec<_>>();
        if actions.is_empty() {
            break;
        }
        for a in actions {
            match a {
                Action::Http(r) => {
                    let dex = serde_json::from_str::<serde_json::Value>(r.body.as_deref().unwrap())
                        .unwrap()["dex"]
                        .as_str()
                        .map(str::to_owned);
                    if kind(&r) == "frontendOpenOrders"
                        && dex.is_some()
                        && dex.as_deref() == hold_orders
                    {
                        held.push(r);
                        continue;
                    }
                    assert!(
                        !(skip_builder_fee && kind(&r) == "maxBuilderFee"),
                        "a builder-fee exempt account read its approval"
                    );
                    let body=match kind(&r).as_str(){"metaAndAssetCtxs" if dex.is_some()=>hip_meta.replace("xyz",dex.as_deref().unwrap()),"metaAndAssetCtxs"=>perps.to_owned(),"perpDexs"=>if hip{listed.clone()}else{"[null]".into()},"userAbstraction"=>format!("\"{mode}\""),"maxBuilderFee"=>approval.into(),"userFees"=>r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#.into(),"clearinghouseState" if dex.is_some()=>r#"{"assetPositions":[],"time":1000}"#.into(),"clearinghouseState"=>STATE.into(),"frontendOpenOrders"=>"[]".into(),"spotClearinghouseState"=>r#"{"balances":[{"coin":"USDC","total":"1100","hold":"0"}],"tokenToAvailableAfterMaintenance":[[0,"1050"]]}"#.into(),"referral"=>r#"{"referredBy":null}"#.into(),"userRole"=>OWNER.into(),other=>panic!("unexpected read {other}")};
                    reply(&mut e, &r, 200, &body);
                }
                Action::WsConnect { socket: s, .. } => {
                    socket = Some(s);
                    e.handle(1000.0, Event::WsOpened { socket: s });
                }
                Action::WsSend { text, .. } => subscriptions.push(text),
                Action::SetTimer { timer, at_ms } if at_ms == 1000.0 => {
                    e.handle(at_ms, Event::TimerFired { timer });
                }
                Action::SetTimer { timer, at_ms } => timers.push((timer, at_ms)),
                _ => {}
            }
        }
    }
    (e, socket.unwrap(), (subscriptions, held), timers)
}
pub fn message(e: &mut Engine<Hyperliquid>, s: SocketId, now: f64, text: &str) {
    note_listed(&serde_json::from_str(text).unwrap_or_default());
    e.handle(now, Event::WsMessage { socket: s, text });
}

/// Drive a real close, its native retry, accepted replacement and handoff wake.
pub fn reconnect(e: &mut Engine<Hyperliquid>, socket: SocketId, now: f64) -> (SocketId, f64) {
    e.handle(now, Event::WsClosed { socket, code: 1006 });
    let (retry, at) = prepared_now(e)
        .into_iter()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if at_ms > now && at_ms <= now + 16000.0 => {
                Some((timer, at_ms))
            }
            _ => None,
        })
        .expect("native bounded reconnect backoff");
    e.handle(at, Event::TimerFired { timer: retry });
    let replacement = prepared_now(e)
        .into_iter()
        .find_map(|action| match action {
            Action::WsConnect { socket, .. } => Some(socket),
            _ => None,
        })
        .expect("replacement socket");
    assert_ne!(replacement, socket);
    e.handle(
        at,
        Event::WsOpened {
            socket: replacement,
        },
    );
    let batch: Vec<_> = prepared_now(e).into_iter().collect();
    assert!(
        !batch.iter().any(|action| matches!(action, Action::Http(_))),
        "refresh must wait for handoff"
    );
    assert!(
        batch
            .iter()
            .any(|action| matches!(action, Action::WsSend { .. })),
        "real private subscription handoff"
    );
    let (wake, wake_at) = batch
        .iter()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == at => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("ordinary handoff ingress");
    e.handle(wake_at, Event::TimerFired { timer: wake });
    (replacement, wake_at)
}
/// Drains actions with failures as the plain text the host renders.
pub trait Plain {
    fn drain_plain(&mut self) -> std::vec::IntoIter<safe_cex_engine::Action>;
}
impl<V: safe_cex_engine::Venue> Plain for safe_cex_engine::Engine<V> {
    fn drain_plain(&mut self) -> std::vec::IntoIter<safe_cex_engine::Action> {
        use safe_cex_engine::{Action, Notice};
        prepared_now(self)
            .into_iter()
            .map(|a| match a {
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    Action::Notice(Notice::CommandFailed {
                        command,
                        error: error.clone(),
                    })
                }
                a => a,
            })
            .collect::<Vec<_>>()
            .into_iter()
    }
}
/// Drains the classified failures, dropping every other action.
pub fn failures<V: safe_cex_engine::Venue>(
    e: &mut safe_cex_engine::Engine<V>,
) -> Vec<safe_cex_engine::VenueError> {
    use safe_cex_engine::{Action, Notice};
    prepared_now(e)
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .collect()
}

/// `scalar` as this test's own agent key, named by its libtest thread. The engine shares
/// one nonce sequence per agent per process, so tests on one agent supersede each other.
pub fn test_agent_secret(scalar: &str) -> String {
    let test = std::thread::current();
    let name = test.name().expect("libtest names each test thread");
    let seed = [name.as_bytes(), b"\0", scalar.as_bytes()].concat();
    format!(
        "0x{}",
        safe_cex_crypto::hex(&safe_cex_crypto::sha256(&seed))
    )
}
pub const TEST_SECRET: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
pub fn agent(
    scalar: &str,
) -> (
    safe_cex_engine::signing::Provider,
    safe_cex_engine::signing::Identities,
) {
    let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex","trimSigning":false}}"#).unwrap();
    let (provider, identities, _) = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
        serde_json::json!({"primary":{"secret":scalar}}).to_string(),
        policy,
        false,
    )
    .unwrap();
    (std::sync::Arc::new(provider), identities)
}

pub fn private_engine(mut options: Options, scalar: String, spot: bool) -> Engine<Hyperliquid> {
    let secret = test_agent_secret(&scalar);
    let address = safe_cex_crypto::ethereum::private_key_address;
    // A key naming the given scalar's wallet keeps naming this test's agent.
    if let (Some(key), Ok(given)) = (options.key.as_mut(), address(&scalar))
        && key.eq_ignore_ascii_case(&given)
    {
        *key = address(&secret).unwrap();
    }
    let (provider, identities) = agent(&secret);
    options.credentials = identities.primary.clone();
    let mut engine = safe_cex_engine::test_support::seeded_engine(if spot {
        Hyperliquid::new_spot(options)
    } else {
        Hyperliquid::new(options)
    });
    engine.set_signer(Some(provider)).unwrap();
    engine.set_identities(identities).unwrap();
    engine.initialize_address_nonce(999.0).unwrap();
    assert!(engine.address_nonce_setup_ready());
    engine
}

/// Native packet oracle only: uses real Prepare/Bind/Claim, without claiming host resource cleanup.
/// A prepared route can wait across calls while the engine holds its Bind for domain pacing.
/// Only Stale may reprepare; every other Claim refusal fails the calling test.
pub fn prepared_now<V: safe_cex_engine::Venue>(engine: &mut Engine<V>) -> Vec<Action> {
    use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
    let now = safe_cex_engine::test_support::dispatch_now(engine);
    engine.prepare_dispatch(now);
    let mut queue = std::collections::VecDeque::from(engine.drain_actions().collect::<Vec<_>>());
    let mut output = AMEND_READS.with_borrow_mut(|reads| std::mem::take(&mut reads.held));
    let mut visits = 0;
    while let Some(action) = queue.pop_front() {
        visits += 1;
        assert!(visits <= 65536, "native packet oracle did not settle");
        match action {
            Action::ManagedHttp(action) => match *action {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } => {
                    if engine.http_preparation_pending(preparation) {
                        assert_eq!(preparation.attempt().request, request.id);
                        engine.http_prepared(
                            now,
                            preparation,
                            Prepared {
                                id: request.id.0,
                                expires_at: None,
                            },
                        );
                    }
                }
                HttpAction::Bind {
                    permit, request, ..
                } => match engine.claim_http(now, permit) {
                    Ok(Claim::Released(_)) => match final_fills_answer(engine, &request) {
                        Some(body) => engine.handle(
                            now,
                            Event::HttpResponse {
                                request: request.id,
                                response: Response {
                                    status: 200,
                                    headers: "",
                                    body: &body,
                                },
                            },
                        ),
                        None => output.push(Action::Http(request)),
                    },
                    Ok(Claim::WaitUntil(_)) => {
                        panic!("use the explicit held-Claim oracle for a host wait")
                    }
                    Err(safe_cex_engine::request_context::Error::Stale) => {
                        let repair: Vec<_> = engine.drain_actions().collect();
                        assert!(repair.iter().any(|action| matches!(
                            action,
                            Action::ManagedHttp(action)
                                if matches!(action.as_ref(), HttpAction::Prepare { preparation, .. }
                                    if preparation.attempt().request == request.id
                                        && engine.http_preparation_pending(*preparation))
                        )), "stale Claim must emit its replacement Prepare");
                        queue.extend(repair);
                    }
                    Err(error) => panic!("unexpected native packet Claim refusal: {error:?}"),
                },
                HttpAction::Cancel { .. } => {}
                HttpAction::BindGroup { .. } => panic!("HL does not admit an atomic domain group"),
            },
            action => output.push(action),
        }
        queue.extend(engine.drain_actions());
    }
    output
}

/// Whether this is a read of one coin's leverage and margin mode.
#[allow(dead_code)]
pub fn reads_setting(r: &HttpRequest) -> bool {
    r.url.ends_with("/info") && kind(r) == "activeAssetData"
}
/// The account's answer to `reads_setting` when it agrees with the store.
#[allow(dead_code)]
pub fn unchanged_setting<V: safe_cex_engine::Venue>(e: &Engine<V>, r: &HttpRequest) -> String {
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    let coin = body["coin"].as_str().unwrap();
    let symbol = format!("{}-PERP", coin.to_uppercase().replace(':', "|"));
    let own = e.store().setting(&symbol).expect("a known coin");
    let isolated = own.margin_type == Some(safe_cex_engine::model::MarginType::Isolated);
    let kind = if isolated { "isolated" } else { "cross" };
    serde_json::json!({"coin":coin,"leverage":{"type":kind,"value":own.leverage}}).to_string()
}
/// Deliver only emitted timers through the supplied horizon; never invent a wake.
pub fn advance_packet_timers<V: safe_cex_engine::Venue>(
    engine: &mut Engine<V>,
    mut actions: Vec<Action>,
    until: f64,
) -> Vec<Action> {
    let mut pending = Vec::new();
    let mut scanned = 0;
    for _ in 0..256 {
        for action in &actions[scanned..] {
            if let Action::SetTimer { timer, at_ms } = action
                && *at_ms <= until
            {
                pending.push((*timer, *at_ms));
            }
        }
        scanned = actions.len();
        pending.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some((timer, at)) = pending.pop() else {
            return actions;
        };
        engine.handle(
            at.max(safe_cex_engine::test_support::dispatch_now(engine)),
            Event::TimerFired { timer },
        );
        actions.extend(prepared_now(engine));
    }
    panic!("native packet timers did not settle");
}

/// What an amend's own reads were answered with, so tests about other things need not
/// spell out the open-orders listing and the ended order's final status (TEAL-1185).
#[derive(Default)]
struct AmendReads {
    /// Actions drained while answering the listing, handed to the next `prepared_now`.
    held: Vec<Action>,
    /// A sized order's `(id, original, filled)`.
    sized: Vec<(String, f64, f64)>,
    listing_by_hand: bool,
    final_by_hand: bool,
}
thread_local! {
    static AMEND_READS: std::cell::RefCell<AmendReads> = Default::default();
}
/// Answers every open-orders read among `actions` with `rows`, and gives what follows.
pub fn answer_open_orders(
    e: &mut Engine<Hyperliquid>,
    actions: &[Action],
    rows: &[serde_json::Value],
) -> Vec<Action> {
    for action in actions {
        if let Action::Http(r) = action
            && r.url.ends_with("/info")
            && kind(r) == "frontendOpenOrders"
        {
            reply(
                e,
                r,
                200,
                &serde_json::Value::from(rows.to_vec()).to_string(),
            );
        }
    }
    prepared_now(e)
}
/// Leaves the open-orders listing an amend reads to the test.
#[allow(dead_code)]
pub fn answer_listing_by_hand() {
    AMEND_READS.with_borrow_mut(|reads| reads.listing_by_hand = true);
}
/// Leaves the ended order's final status to the test.
#[allow(dead_code)]
pub fn answer_final_by_hand() {
    AMEND_READS.with_borrow_mut(|reads| reads.final_by_hand = true);
}
/// Answers an amended order's outstanding `orderStatus` with this status and sizes.
#[allow(dead_code)]
pub fn answer_final(
    e: &mut Engine<Hyperliquid>,
    r: &HttpRequest,
    status: &str,
    orig: f64,
    open: f64,
) {
    assert_eq!(kind(r), "orderStatus");
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    // A read by client ID names the newest order that had it.
    let (oid, cloid) = match body["oid"].is_string() {
        true => (serde_json::json!(1_000), body["oid"].clone()),
        false => (body["oid"].clone(), serde_json::Value::Null),
    };
    let answer = serde_json::json!({"status":"order","order":{"order":{
        "coin":"BTC","oid":oid,"cloid":cloid,"side":"B","limitPx":"1",
        "origSz":orig.to_string(),"sz":open.to_string(),
    },"status":status}});
    reply(e, r, 200, &answer.to_string());
}
/// The ended order's final status: cancelled with the fills it was sized with.
fn final_fills_answer<V: safe_cex_engine::Venue>(e: &Engine<V>, r: &HttpRequest) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref()?).ok()?;
    if body["type"] != "orderStatus" {
        return None;
    }
    let id = body["oid"].to_string();
    if e.store().order(&id).is_some() {
        return None;
    }
    AMEND_READS.with_borrow(|reads| {
        let (_, orig, filled) = reads.sized.iter().rev().find(|row| row.0 == id)?;
        (!reads.final_by_hand).then(|| {
            serde_json::json!({"status":"order","order":{"order":{
                "coin":"BTC","oid":id.parse::<u64>().unwrap(),"side":"B","limitPx":"1",
                "origSz":orig.to_string(),"sz":(orig - filled).to_string(),
            },"status":"canceled"}})
            .to_string()
        })
    })
}
/// The open-orders listing that follows a plain limit's status, from the same row.
pub fn answer_listing(e: &mut Engine<Hyperliquid>, id: &str, orig: f64, open: f64) {
    AMEND_READS.with_borrow_mut(|reads| reads.sized.push((id.to_owned(), orig, orig - open)));
    if AMEND_READS.with_borrow(|reads| reads.listing_by_hand) {
        return;
    }
    let mut actions = prepared_now(e);
    let listing = actions
        .iter()
        .rposition(|a| matches!(a, Action::Http(r) if kind(r) == "frontendOpenOrders"));
    if let Some(index) = listing {
        let Action::Http(r) = actions.remove(index) else {
            unreachable!()
        };
        let row = serde_json::json!([{"coin":"BTC","oid":id.parse::<u64>().unwrap(),"side":"B",
            "origSz":orig.to_string(),"sz":open.to_string(),"children":[]}]);
        reply(e, &r, 200, &row.to_string());
    }
    AMEND_READS.with_borrow_mut(|reads| reads.held = actions);
}

/// The fresh reads an amend sizes itself with, answered from the stored row.
pub fn answer_order_status(e: &mut Engine<Hyperliquid>, r: &HttpRequest) {
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    let id = body["oid"].to_string();
    let order = e.store().order(&id).expect("amended order").clone();
    let side = if order.side == safe_cex_engine::model::OrderSide::Buy {
        "B"
    } else {
        "A"
    };
    let native = match order.kind {
        safe_cex_engine::model::OrderType::StopLoss => "Stop Market",
        safe_cex_engine::model::OrderType::TakeProfit => "Take Profit Market",
        _ => "Limit",
    };
    let trigger = native != "Limit";
    let coin = e.store().market(&order.symbol).unwrap().id.clone();
    let reply_body = serde_json::json!({"status":"order","order":{"order":{
        "coin":coin,"oid":id.parse::<u64>().unwrap(),"side":side,"limitPx":order.price.to_string(),
        "origSz":order.amount.to_string(),"sz":order.remaining.to_string(),"reduceOnly":order.reduce_only,
        "orderType":native,"triggerPx":trigger.then(||order.price.to_string()),"isTrigger":trigger,
        "isPositionTpsl":trigger && order.amount == 0.,"cloid":order.client_order_id,"children":[]
    },"status":"open"}}).to_string();
    reply(e, r, 200, &reply_body);
}

pub const ENGINE_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
/// A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
pub const SETTING_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check the setting before trying again.";

pub fn assert_unknown_publication(
    error: &serde_json::Value,
    events: &[safe_cex_engine::log::LogEvent],
    command: safe_cex_engine::CommandId,
) {
    assert_eq!(
        events
            .iter()
            .filter(|event| event.code == "order.outcome_unknown")
            .count(),
        1,
        "Unknown telemetry must be emitted: {events:?}"
    );
    let message = error["message"].as_str().unwrap_or_default();
    let (standard, http) = if message.contains(SETTING_UNKNOWN_TEXT) {
        (
            SETTING_UNKNOWN_TEXT,
            "The exchange reply didn’t confirm this change. Check the setting before trying again.",
        )
    } else {
        (
            ENGINE_UNKNOWN_TEXT,
            safe_cex_engine::UNKNOWN_HTTP_OUTCOME_TEXT,
        )
    };
    assert_eq!(error["outcome"], "unknown");
    assert!(
        error["message"]
            .as_str()
            .expect("terminal message")
            .contains(standard),
        "{error}"
    );
    let elements = error["elements"].as_array().expect("published journal");
    let unknown: Vec<_> = elements
        .iter()
        .filter(|row| row["status"] == "unknown")
        .collect();
    assert!(!unknown.is_empty(), "Unknown element must remain explicit");
    for row in &unknown {
        let message = row["error"]["message"].as_str().expect("element message");
        // Engine-sealed HTTP rows keep the engine's unproven-envelope guidance.
        assert!(
            message.contains(standard) || message.contains(http),
            "{row}"
        );
    }
    let placed = elements
        .iter()
        .filter(|row| row["status"] == "placed")
        .flat_map(|row| row["orderIds"].as_array().expect("native IDs"))
        .map(|id| id.as_str().expect("native ID"))
        .collect::<Vec<_>>()
        .join(",");
    let indices = unknown
        .iter()
        .map(|row| row["index"].as_u64().expect("logical index").to_string())
        .collect::<Vec<_>>()
        .join(",");
    let emitted: Vec<_> = events
        .iter()
        .filter(|event| event.code == "order.outcome_unknown")
        .collect();
    assert_eq!(emitted.len(), 1, "one Unknown telemetry event: {events:?}");
    let event = emitted[0];
    assert_unknown_projection(event);
    // Telemetry keeps the engine wording; only the user-facing setting text changes.
    assert!(event.message.contains(ENGINE_UNKNOWN_TEXT), "{event:?}");
    let field = |key| {
        event
            .fields
            .iter()
            .find(|(name, _)| *name == key)
            .and_then(|(_, value)| value.as_str())
    };
    assert_eq!(
        field("command"),
        Some(format!("command.{command}").as_str())
    );
    assert_eq!(field("outcome"), Some("unknown"));
    assert_eq!(field("placedOrderIds"), Some(placed.as_str()));
    assert_eq!(field("unknownIndices"), Some(indices.as_str()));
}

pub fn assert_unknown_projection(event: &safe_cex_engine::LogEvent) {
    let command = regex::Regex::new(r"\A[a-zA-Z][a-zA-Z0-9_.-]{0,63}\z").unwrap();
    let request = regex::Regex::new(r"^[0-9]{1,20}$").unwrap();
    let order = regex::Regex::new(r"\A[0-9]{1,32}\z").unwrap();
    let index = regex::Regex::new(r"\A[0-9]{1,5}\z").unwrap();
    let forbidden = regex::Regex::new(
        r"(?i)https?://|/exchange|/info|\?|&|=|body|payload|signature|api_key|SYNTHETIC",
    )
    .unwrap();
    let mut names = std::collections::HashSet::new();
    for (key, value) in &event.fields {
        assert!(names.insert(key), "duplicate field");
        assert!(
            matches!(
                *key,
                "command" | "outcome" | "placedOrderIds" | "unknownIndices" | "request" | "status"
            ),
            "extra field"
        );
        assert!(!forbidden.is_match(key));
        assert!(
            !forbidden.is_match(&format!("{value:?}")),
            "unsafe field {key}"
        );
        match *key {
            "command" => assert!(command.is_match(value.as_str().unwrap())),
            "request" => assert!(request.is_match(value.as_str().unwrap())),
            "outcome" => assert_eq!(value.as_str(), Some("unknown")),
            "placedOrderIds" | "unknownIndices" => {
                let value = value.as_str().unwrap();
                let entries: Vec<_> = if value.is_empty() {
                    vec![]
                } else {
                    value.split(',').collect()
                };
                assert!(entries.len() <= 16, "NX list cap");
                for entry in entries {
                    if *key == "placedOrderIds" {
                        assert!(order.is_match(entry));
                    } else {
                        assert!(index.is_match(entry));
                        assert!(entry.parse::<u16>().is_ok());
                    }
                }
            }
            "status" => match value {
                safe_cex_engine::log::Value::Num(status) => {
                    assert!(status.fract() == 0. && (100. ..=599.).contains(status))
                }
                _ => panic!("status must be a number"),
            },
            _ => unreachable!(),
        }
    }
    assert_eq!(
        event
            .fields
            .iter()
            .find(|(key, _)| *key == "outcome")
            .and_then(|(_, value)| value.as_str()),
        Some("unknown")
    );
}

/// Native modify fixtures supply an actual opposing quote rather than a ticker reference.
pub fn subscribe_amend_quote(e: &mut Engine<Hyperliquid>, socket: SocketId, at: f64) {
    e.handle(
        at,
        Event::Command(safe_cex_engine::Command::SubscribeOrderBook {
            symbol: "BTC-PERP".into(),
        }),
    );
    prepared_now(e);
    amend_quote(e, socket, at);
    prepared_now(e);
}
pub fn amend_quote(e: &mut Engine<Hyperliquid>, socket: SocketId, at: f64) {
    message(e, socket, at, &serde_json::json!({"channel":"bbo","data":{"coin":"BTC","time":at,"bbo":[{"px":"99","sz":"1","n":1},{"px":"101","sz":"1","n":1}]}}).to_string());
}
/// The coin a read names.
#[allow(dead_code)]
pub fn coin(r: &HttpRequest) -> String {
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    body["coin"].as_str().unwrap().to_owned()
}
/// Takes every routine read there is, to the last unit: until not even a read of 2 leaves any more.
pub fn use_up_routine_reads(e: &mut Engine<Hyperliquid>) {
    use safe_cex_engine::{Command, Query, test_support};
    let now = test_support::dispatch_now(e).max(2000.);
    for command in 100..160 {
        let query = Query::Fills {
            symbol: Some("BTC-PERP".into()),
            order_id: Some("1".into()),
            from_ms: Some(1.),
            to_ms: None,
            limit: None,
        };
        e.handle(now, Event::Command(Command::Query { command, query }));
    }
    test_support::prepared_now(e);
    for command in 200..400 {
        let query = Query::OrderByClientId {
            symbol: "BTC-PERP".into(),
            client_order_id: format!("0x{command:032x}"),
        };
        e.handle(now, Event::Command(Command::Query { command, query }));
        let actions = test_support::prepared_now(e);
        if !actions.iter().any(|a| matches!(a, Action::Http(_))) {
            return;
        }
    }
    panic!("the routine reads stop somewhere");
}
