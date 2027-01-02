//! `risk_policy_read` against a scripted web route and accounts without an engine behind them.
use super::delegated_retention_tests::resident_with_identity;
use super::*;
use crate::algos::AlgoInput;
use crate::envelope::RiskPolicy;
use crate::resident_auto_stop::Delivery;
use crate::risk_policy_read::{Notice, PolicyReads, named_revision};
use tokio::time::Instant;

const MINUTE: Duration = Duration::from_secs(60);
type Inbox = mpsc::UnboundedReceiver<AlgoInput>;
type Reply = Result<(u16, Value), ()>;

/// The route's answers, by how many were asked before; and when each was asked, with its body.
struct Route {
    asked: Arc<Mutex<Vec<(Instant, Value)>>>,
    registry: Arc<Registry>,
}

fn route(answer: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Route {
    route_taking(Duration::ZERO, answer)
}

fn route_taking(takes: Duration, answer: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Route {
    route_for(takes, move |asked, _| answer(asked))
}

fn route_for(
    takes: Duration,
    answer: impl Fn(usize, &Value) -> Reply + Send + Sync + 'static,
) -> Route {
    let asked: Arc<Mutex<Vec<(Instant, Value)>>> = Arc::default();
    let log = asked.clone();
    let transport: crate::farthest_brackets::Transport = Arc::new(move |body, _| {
        let mut log = log.lock().unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let reply = answer(log.len(), &body);
        log.push((Instant::now(), body));
        Box::pin(async move {
            tokio::time::sleep(takes).await;
            reply.map(|(status, body)| (status, body.to_string().into_bytes()))
        })
    });
    let registry = Arc::try_unwrap(tests::registry()).ok().unwrap();
    let registry = Arc::new(registry.with_policy_reads(PolicyReads::new(transport)));
    Route { asked, registry }
}

fn policy(revision: u64, on: bool) -> Reply {
    with_exclusions(revision, on, json!({}))
}

fn with_exclusions(revision: u64, on: bool, excluded: Value) -> Reply {
    let records = json!({"plannedStops": {}, "frozen": {}, "excluded": excluded, "owned": {}});
    let account = json!({"mode": {"enabled": on, "autoStopLoss": on}, "records": records});
    let accounts = json!({"synthetic-main": account});
    Ok((200, json!({"revision": revision, "accounts": accounts})))
}

/// What reached the account's algo host: each policy as `(revision, on)`, and each word on whether
/// it can be read.
fn taken(inbox: &mut Inbox) -> (Vec<Delivery>, Vec<bool>) {
    let (mut policies, mut unread) = (Vec::new(), Vec::new());
    while let Ok(input) = inbox.try_recv() {
        match input {
            AlgoInput::RiskPolicy(mut delivery) => {
                delivery.transit = None; // it was taken
                policies.push(*delivery);
            }
            AlgoInput::RiskPolicyUnread(now) => unread.push(now),
            _ => {}
        }
    }
    (policies, unread)
}

fn revisions(policies: &[Delivery]) -> Vec<(u64, bool)> {
    (policies.iter())
        .map(|policy| (policy.revision, policy.mode["autoStopLoss"] == true))
        .collect()
}

fn notice(revision: Option<u64>) -> Notice {
    Notice {
        user_id: "A".into(),
        revision,
    }
}

/// The router's message, answered while the account's algo host takes what reaches it.
async fn confirm(route: &Route, inbox: &mut Inbox, revision: u64) -> crate::risk_policy_read::Told {
    let take = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            taken(inbox);
        }
    };
    let notice = notice(Some(revision));
    tokio::select! {
        told = route.registry.policy_reads.notice(&route.registry, &notice) => told,
        () = take => unreachable!(),
    }
}

async fn run<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F) {
    tokio::task::LocalSet::new().run_until(test()).await;
}

/// The revision is given out before the save, so what is read at first is older.
#[tokio::test(start_paused = true)]
async fn a_named_revision_is_read_until_the_save_shows() {
    run(async || {
        let route = route(|asked| policy(if asked < 2 { 5 } else { 6 }, asked < 2));
        let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
        let started = Instant::now();
        let registry = route.registry.clone();
        let told = tokio::spawn(async move {
            let notice = notice(Some(6));
            registry.policy_reads.notice(&registry, &notice).await
        });
        let mut policies = Vec::new();
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            policies.extend(taken(&mut inbox).0);
        }
        assert_eq!(revisions(&policies), [(5, true), (5, true), (6, false)]);
        let told = told.await.unwrap();
        assert_eq!((told.applied, told.revision, told.accounts), (true, 6, 1));
        let asked = route.asked.lock().unwrap();
        let at: Vec<_> = (asked.iter())
            .map(|(at, _)| (*at - started).as_millis())
            .collect();
        assert_eq!(at, [0, 250, 750]);
        assert_eq!(
            asked[0].1,
            json!({"userId": "A", "accounts": ["synthetic-main"]})
        );
    })
    .await;
}

/// Not applied while the algo host has not taken it, however long the policy was read ago.
#[tokio::test(start_paused = true)]
async fn off_is_confirmed_only_once_the_account_took_it() {
    run(async || {
        let route = route(|_| policy(6, false));
        let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
        let reads = &route.registry.policy_reads;
        let told = reads.notice(&route.registry, &notice(Some(6))).await;
        assert!(!told.applied, "{told:?}");
        assert_eq!(revisions(&taken(&mut inbox).0), [(6, false)]);
        let told = confirm(&route, &mut inbox, 6).await;
        assert!(told.applied, "{told:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn reads_that_fail_for_a_minute_are_told_until_one_works() {
    run(async || {
        for failure in [
            Err(()),
            Ok((503, json!({}))),
            Ok((200, json!({"revision": 6}))),
        ] {
            let working = Arc::new(AtomicBool::new(false));
            let works = working.clone();
            let route = route(move |_| {
                if works.load(Ordering::Relaxed) {
                    policy(6, true)
                } else {
                    failure.clone()
                }
            });
            let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
            let reads = &route.registry.policy_reads;
            reads.ask(&route.registry, "A", Some(6));
            tokio::time::sleep(MINUTE - Duration::from_secs(1)).await;
            let (policies, unread) = taken(&mut inbox);
            assert!(policies.is_empty() && unread.is_empty());
            tokio::time::sleep(Duration::from_secs(15)).await;
            assert!(taken(&mut inbox).1.contains(&true));
            assert!(route.asked.lock().unwrap().len() < 20, "it backs off");
            let shows = |line: &str| {
                let text = reads.metrics(&route.registry);
                assert!(text.lines().any(|shown| shown == line), "{line}: {text}");
            };
            shows("exchange_server_risk_policy_read_state{state=\"on\"} 1");
            shows("exchange_server_risk_policy_reads_total{result=\"ok\"} 0");
            shows("exchange_server_risk_policy_unread_accounts 1");
            working.store(true, Ordering::Relaxed);
            tokio::time::sleep(MINUTE).await;
            let (policies, unread) = taken(&mut inbox);
            assert_eq!(unread.last(), Some(&false));
            assert_eq!(revisions(&policies), [(6, true)]);
            shows("exchange_server_risk_policy_reads_total{result=\"ok\"} 1");
            shows("exchange_server_risk_policy_unread_accounts 0");
        }
    })
    .await;
}

/// A 429 says when to come back. Nothing is asked before, whatever comes up, and then at once.
#[tokio::test(start_paused = true)]
async fn a_limit_is_waited_out_as_long_as_it_says() {
    run(async || {
        for (after, seconds) in [(json!(20), 20), (json!("soon"), 60), (json!(86_400), 60)] {
            let says = after.clone();
            let route = route(move |asked| match asked {
                0 => Ok((429, says.clone())),
                _ => policy(6, false),
            });
            let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
            let reads = &route.registry.policy_reads;
            reads.ask(&route.registry, "A", Some(6));
            tokio::time::sleep(Duration::from_secs(seconds - 1)).await;
            reads.ask(&route.registry, "A", Some(6));
            tokio::time::sleep(Duration::from_millis(900)).await;
            assert_eq!(route.asked.lock().unwrap().len(), 1, "{after}");
            assert!(taken(&mut inbox).0.is_empty(), "no empty policy meanwhile");
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(revisions(&taken(&mut inbox).0), [(6, false)], "{after}");
            assert_eq!(route.asked.lock().unwrap().len(), 2, "{after}");
        }
    })
    .await;
}

/// Turned away by a firewall (403) or a limit (429), a read is a failed one: the account keeps the
/// settings it has and hears so after a minute, and the next read that works counts.
#[tokio::test(start_paused = true)]
async fn a_read_that_is_turned_away_keeps_the_last_settings() {
    run(async || {
        for status in [403, 429] {
            let refused = Arc::new(AtomicBool::new(false));
            let refuses = refused.clone();
            let route = route(move |asked| match refuses.load(Ordering::Relaxed) {
                true => Ok((status, json!(5))),
                false => policy(if asked == 0 { 5 } else { 6 }, asked == 0),
            });
            let (account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
            let reads = &route.registry.policy_reads;
            reads.ask(&route.registry, "A", Some(5));
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(revisions(&taken(&mut inbox).0), [(5, true)]);

            refused.store(true, Ordering::Relaxed);
            let told = confirm(&route, &mut inbox, 6).await;
            assert!(!told.applied && told.revision == 5, "{status}: {told:?}");
            tokio::time::sleep(MINUTE + Duration::from_secs(15)).await;
            let (policies, unread) = taken(&mut inbox);
            assert!(policies.is_empty(), "{status}: nothing replaces the last");
            assert_eq!(unread, [true], "{status}");
            assert_eq!(account.running.risk_revision(), 5, "{status}");

            refused.store(false, Ordering::Relaxed);
            tokio::time::sleep(MINUTE).await;
            assert_eq!(revisions(&taken(&mut inbox).0), [(6, false)], "{status}");
        }
    })
    .await;
}

/// Reads work and never show the revision: the stored policy stays, nobody is alarmed, and it is
/// looked at once more.
#[tokio::test(start_paused = true)]
async fn a_revision_that_was_never_saved_ends_quietly() {
    run(async || {
        let route = route(|_| policy(5, true));
        let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
        let reads = &route.registry.policy_reads;
        reads.ask(&route.registry, "A", Some(6));
        tokio::time::sleep(MINUTE + Duration::from_secs(15)).await;
        let (policies, unread) = taken(&mut inbox);
        assert!(unread.is_empty());
        assert!(revisions(&policies).iter().all(|seen| *seen == (5, true)));
        let asked = || route.asked.lock().unwrap().len();
        let before = asked();
        tokio::time::sleep(4 * MINUTE).await;
        assert_eq!(asked(), before, "nothing polls");
        tokio::time::sleep(60 * MINUTE).await;
        assert_eq!(asked(), before + 1, "the late look");
        taken(&mut inbox);
        let told = reads.notice(&route.registry, &notice(Some(7))).await;
        assert!(!told.applied, "the next one is waited for again");
    })
    .await;
}

/// A change that raises no revision, told while a read that may be from before it is out.
#[tokio::test(start_paused = true)]
async fn a_change_during_a_read_is_read_after_it() {
    run(async || {
        let second = Duration::from_secs(1);
        let excluded = json!({"synthetic-main": {"BTCUSDT": {"long": true}}});
        let after = excluded.clone();
        let route = route_taking(second, move |asked| {
            let excluded = if asked == 0 { json!({}) } else { after.clone() };
            with_exclusions(5, true, excluded)
        });
        let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
        let reads = &route.registry.policy_reads;
        reads.ask(&route.registry, "A", None);
        tokio::time::sleep(second / 2).await;
        reads.ask(&route.registry, "A", None);
        reads.ask(&route.registry, "A", None);
        tokio::time::sleep(10 * second).await;
        assert_eq!(route.asked.lock().unwrap().len(), 2, "one more for both");
        let policies = taken(&mut inbox).0;
        assert_eq!(policies.len(), 1, "the one from before it is dropped");
        assert_eq!(policies[0].excluded, excluded);
    })
    .await;
}

/// The user moves while the save is on its way: the old server hears of revision 6, the new one
/// from the header of the connection that starts the account there. Both read the older row first.
#[tokio::test(start_paused = true)]
async fn a_change_during_a_move_reaches_the_account_on_either_server() {
    run(async || {
        let saved = Arc::new(AtomicBool::new(false));
        let server = || {
            let saved = saved.clone();
            route(move |_| {
                let saved = saved.load(Ordering::Relaxed);
                policy(if saved { 6 } else { 5 }, !saved)
            })
        };
        let (old, new) = (server(), server());
        let (leaves, mut old_inbox) = resident_with_identity(&old.registry, "A", Some("key"));
        old.registry.policy_reads.ask(&old.registry, "A", Some(6));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(revisions(&taken(&mut old_inbox).0), [(5, true)]);
        // It starts on the new server, still from the older row.
        new.registry
            .policy_reads
            .named("A", named_revision("6").unwrap());
        let (_arrives, mut new_inbox) = resident_with_identity(&new.registry, "A", Some("key"));
        new.registry.policy_reads.ask(&new.registry, "A", None);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(revisions(&taken(&mut new_inbox).0), [(5, true)]);
        saved.store(true, Ordering::Relaxed);
        old.registry.dispose(&leaves, Disposal::SocketClosed);
        tokio::time::sleep(5 * Duration::from_secs(1)).await;
        assert_eq!(taken(&mut new_inbox).0.last().unwrap().revision, 6);
        let told = confirm(&new, &mut new_inbox, 6).await;
        assert!(told.applied && told.accounts == 1, "{told:?}");
        // The old one has nothing left that could act, and reads no more.
        let told = (old.registry.policy_reads)
            .notice(&old.registry, &notice(Some(6)))
            .await;
        assert_eq!((told.applied, told.accounts), (true, 0));
        let asked = old.asked.lock().unwrap().len();
        tokio::time::sleep(10 * MINUTE).await;
        assert_eq!(old.asked.lock().unwrap().len(), asked);
    })
    .await;
}

/// A client that says what is stored costs nothing; one that differs has the row read, which wins.
#[tokio::test(start_paused = true)]
async fn a_clients_report_that_differs_is_checked_against_the_stored_row() {
    run(async || {
        let route = route(|_| policy(5, false));
        let (account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
        let reads = &route.registry.policy_reads;
        reads.ask(&route.registry, "A", None);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let report = |on: bool| -> RiskPolicy {
            serde_json::from_value(json!({"accountName": "synthetic-main", "revision": 5,
                "mode": {"enabled": on, "autoStopLoss": on}, "plannedStops": {}, "frozen": {},
                "excluded": {}, "owned": {}}))
            .unwrap()
        };
        let asked = || route.asked.lock().unwrap().len();
        reads.reported(&route.registry, &account, &report(false));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked(), 1);
        taken(&mut inbox);
        reads.reported(&route.registry, &account, &report(true));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked(), 2);
        assert_eq!(revisions(&taken(&mut inbox).0), [(5, false)]);
    })
    .await;
}

/// Auto SL on with records that cannot be read would place stops where the trader excluded them;
/// off places none, so it needs no records. Neither may reach the account as a report without
/// records, which hands Auto SL back to a client that is not there.
#[tokio::test(start_paused = true)]
async fn unreadable_records_stop_an_on_and_never_an_off() {
    run(async || {
        let whole = json!({"plannedStops": {}, "frozen": {}, "excluded": {}, "owned": {}});
        let broken = |member: &str, value: Value| {
            let mut records = whole.clone();
            records[member] = value;
            json!({"records": records})
        };
        for account in [
            json!({"unsendable": true}),
            json!({}),
            broken("frozen", Value::Null),
            broken("excluded", json!([])),
            broken("owned", json!("x")),
            broken(
                "plannedStops",
                json!({"synthetic-main": {"BTCUSDT": {"long": "x"}}}),
            ),
        ] {
            for on in [true, false] {
                let mut told = account.clone();
                told["mode"] = json!({"enabled": on, "autoStopLoss": on});
                let name = format!("{on} {told}");
                let route = route(move |_| {
                    let accounts = json!({"synthetic-main": told});
                    Ok((200, json!({"revision": 6, "accounts": accounts})))
                });
                let (_account, mut inbox) =
                    resident_with_identity(&route.registry, "A", Some("key"));
                let reads = &route.registry.policy_reads;
                reads.ask(&route.registry, "A", Some(6));
                tokio::time::sleep(MINUTE + Duration::from_secs(15)).await;
                let (policies, unread) = taken(&mut inbox);
                assert!(policies.iter().all(|policy| !policy.mode_only), "{name}");
                if on {
                    assert!(policies.is_empty(), "{name}");
                    assert_eq!(unread, [true], "{name}");
                    let told = confirm(&route, &mut inbox, 6).await;
                    assert!(!told.applied, "{name}");
                    let asked = route.asked.lock().unwrap().len();
                    tokio::time::sleep(60 * MINUTE).await;
                    assert_eq!(route.asked.lock().unwrap().len(), asked, "no clock");
                } else {
                    assert_eq!(revisions(&policies), [(6, false)], "{name}");
                    assert!(unread.is_empty() && policies[0].keeps_records, "{name}");
                }
            }
        }
    })
    .await;
}

/// Each asked account as the route knows it: `rows` by name, and anything else unnamed.
fn by_name(rows: Value) -> impl Fn(usize, &Value) -> Reply {
    move |_, body| {
        let asked = body["accounts"].as_array().unwrap().iter();
        let mut accounts = serde_json::Map::new();
        for name in asked.map(|name| name.as_str().unwrap()) {
            let unnamed = json!({"mode": {"enabled": true, "autoStopLoss": true}, "named": false});
            accounts.insert(name.into(), rows.get(name).cloned().unwrap_or(unnamed));
        }
        Ok((200, json!({"revision": 6, "accounts": accounts})))
    }
}

fn excluding(name: &str) -> Value {
    let excluded = json!({ name: {"BTCUSDT": {"long": true}} });
    json!({"mode": {"enabled": true, "autoStopLoss": true}, "records":
        {"plannedStops": {}, "frozen": {}, "excluded": excluded, "owned": {}}})
}

/// One account's broken records are that account's alone.
#[tokio::test(start_paused = true)]
async fn an_account_with_unreadable_records_holds_up_no_other() {
    run(async || {
        let mut broken = excluding("Broken");
        broken["records"]["frozen"] = Value::Null;
        let rows = json!({"Good": excluding("Good"), "Broken": broken});
        let route = route_for(Duration::ZERO, by_name(rows));
        let (good, mut good_inbox) = resident_with_identity(&route.registry, "A", Some("one"));
        let (broken, mut broken_inbox) = resident_with_identity(&route.registry, "A", Some("two"));
        let reads = &route.registry.policy_reads;
        reads.joined(&route.registry, &good, "Good");
        reads.joined(&route.registry, &broken, "Broken");
        tokio::time::sleep(2 * MINUTE).await;
        let (policies, unread) = taken(&mut good_inbox);
        assert!(!policies.is_empty() && unread.is_empty());
        let (policies, unread) = taken(&mut broken_inbox);
        assert!(policies.is_empty());
        assert_eq!(unread, [true]);
    })
    .await;
}

/// The trader gave an account's old name to another one. Whatever is stored under it is the other's.
#[tokio::test(start_paused = true)]
async fn an_account_never_takes_what_is_stored_for_another_under_its_old_name() {
    run(async || {
        let rows = json!({"Main": excluding("Main")});
        let route = route_for(Duration::ZERO, by_name(rows));
        let (old, mut old_inbox) = resident_with_identity(&route.registry, "A", Some("one"));
        let (new, mut new_inbox) = resident_with_identity(&route.registry, "A", Some("two"));
        let reads = &route.registry.policy_reads;
        reads.joined(&route.registry, &old, "Main");
        reads.joined(&route.registry, &new, "Main");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let policies = taken(&mut new_inbox).0;
        assert_eq!(
            policies[0].excluded,
            json!({"synthetic-main": {"BTCUSDT": {"long": true}}})
        );
        let policies = taken(&mut old_inbox).0;
        assert!(policies.iter().all(|policy| policy.keeps_records));
        assert_eq!(policies[0].excluded, json!({}), "only the mode");
        // Renamed by its own client, it is read under that name.
        reads.joined(&route.registry, &old, "Other");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let asked = route.asked.lock().unwrap();
        let (_, asked) = asked.last().unwrap();
        assert_eq!(asked["accounts"], json!(["Main", "Other"]));
    })
    .await;
}

#[test]
fn the_read_has_a_key_of_its_own_and_a_bad_setting_only_turns_it_off() {
    use crate::risk_policy_read::{TOKEN_ENV, URL_ENV};
    assert_eq!(TOKEN_ENV, "TEALSTREET_RISK_POLICY_TOKEN");
    assert_eq!(URL_ENV, "TEALSTREET_RISK_POLICY_URL");
    let url = Some("https://app.invalid/api/internal/risk-policy");
    for (url, token, state) in [
        (None, None, "off"),
        (None, Some("key"), "off"),
        (url, Some("key"), "on"),
        // Neither keeps the server from starting: it goes on as without the URL.
        (url, None, "misconfigured"),
        (Some("http://app.invalid/"), Some("key"), "misconfigured"),
        (Some("no address"), Some("key"), "misconfigured"),
    ] {
        let reads = PolicyReads::parse(url, token);
        assert_eq!(
            (reads.state(), reads.on()),
            (state, state == "on"),
            "{url:?} {token:?}"
        );
    }
}

/// An account the stored settings do not name still hears the mode; its records are no news.
#[tokio::test(start_paused = true)]
async fn an_account_the_settings_do_not_name_takes_only_the_mode() {
    run(async || {
        for named in [json!(null), json!(true), json!(false)] {
            let keeps = named == false;
            let route = route(move |_| {
                let (status, mut body) = policy(6, false).unwrap();
                if !named.is_null() {
                    body["accounts"]["synthetic-main"]["named"] = named.clone();
                }
                Ok((status, body))
            });
            let (_account, mut inbox) = resident_with_identity(&route.registry, "A", Some("key"));
            let reads = &route.registry.policy_reads;
            reads.ask(&route.registry, "A", Some(6));
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (policies, unread) = taken(&mut inbox);
            assert_eq!(revisions(&policies), [(6, false)]);
            assert_eq!(policies[0].keeps_records, keeps);
            assert!(unread.is_empty());
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_user_without_an_account_here_costs_no_read() {
    run(async || {
        let route = route(|_| policy(5, true));
        let told = (route.registry.policy_reads)
            .notice(&route.registry, &notice(Some(6)))
            .await;
        assert_eq!((told.applied, told.accounts), (true, 0));
        assert!(route.asked.lock().unwrap().is_empty());
        assert!(!PolicyReads::default().on(), "without an address it is off");
        for bad in ["", "-1", "6.5", "9007199254740992", "x"] {
            assert_eq!(named_revision(bad), None, "{bad}");
        }
    })
    .await;
}

/// The file the router's tests read too: its messages, sent 100 ms apart to a route that takes
/// 200 ms, and the answer to the last one.
#[tokio::test(start_paused = true)]
async fn the_routers_messages_are_answered_as_agreed() {
    run(async || {
        let file = include_str!("../tests/data/risk-policy-messages.json");
        let file: Value = serde_json::from_str(file).unwrap();
        assert_eq!(file["headerName"], crate::risk_policy_read::REVISION_HEADER);
        for (header, revision) in file["headers"].as_object().unwrap() {
            assert_eq!(named_revision(header), revision.as_u64(), "{header}");
        }
        for case in file["cases"].as_array().unwrap() {
            let name = &case["name"];
            let stored: Vec<u64> = serde_json::from_value(case["stored"].clone()).unwrap();
            let route = route_taking(Duration::from_millis(200), move |asked| {
                policy(stored[asked.min(stored.len() - 1)], true)
            });
            let held = (case["delegated"] == true)
                .then(|| resident_with_identity(&route.registry, "A", Some("key")));
            let (_account, mut inbox) = held.unzip();
            let reads = &route.registry.policy_reads;
            let messages = case["messages"].as_array().unwrap();
            let (last, before) = messages.split_last().unwrap();
            for message in before {
                let message: Notice = serde_json::from_value(message.clone()).unwrap();
                reads.ask(&route.registry, &message.user_id, message.revision);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let last: Notice = serde_json::from_value(last.clone()).unwrap();
            let told = match &mut inbox {
                Some(inbox) => {
                    let take = async {
                        loop {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            taken(inbox);
                        }
                    };
                    tokio::select! {
                        told = reads.notice(&route.registry, &last) => told,
                        () = take => unreachable!(),
                    }
                }
                None => reads.notice(&route.registry, &last).await,
            };
            assert_eq!(
                serde_json::to_value(&told).unwrap(),
                case["answer"],
                "{name}"
            );
            assert_eq!(route.asked.lock().unwrap().len(), case["reads"], "{name}");
        }
    })
    .await;
}
