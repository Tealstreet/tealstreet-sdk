use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn stop(n: usize) -> EndedStop {
    serde_json::from_value(json!({
        "clientId": format!("0x{n:032x}"), "orderId": "123456789012", "symbol": "FARTCOIN",
        "side": "sell", "size": 1234567.125, "trigger": 0.000123456, "expiresAt": 1798797072000u64,
        "answered": false, "told": false,
    }))
    .unwrap()
}

fn grid(id: &str, stops: usize) -> EndedGrid {
    EndedGrid {
        id: id.into(),
        ended_at: 1_798_797_072_000,
        stops: (0..stops).map(stop).collect(),
    }
}

/// A router that answers from a script, and then with a server error.
fn link(answers: Vec<(u16, Value)>) -> (Link, Arc<Mutex<Vec<Value>>>, Arc<AtomicU64>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (kept, answers) = (seen.clone(), Mutex::new(answers.into_iter()));
    let transport: Transport = Arc::new(move |body| {
        assert!(body.len() < 16 * 1024, "{}", body.len());
        kept.lock()
            .unwrap()
            .push(serde_json::from_slice(&body).unwrap());
        let answer = answers.lock().unwrap().next();
        let (status, answer) = answer.unwrap_or((503, json!({"error": "storage-unavailable"})));
        Box::pin(async move { Ok((status, answer.to_string().into_bytes())) })
    });
    let epoch = Arc::new(AtomicU64::new(7));
    let now = epoch.clone();
    let link = Link {
        transport,
        user: "u".into(),
        account: "a".repeat(64),
        box_id: "box-1".into(),
        epoch: Box::new(move || Some(now.load(Ordering::SeqCst)).filter(|epoch| *epoch > 0)),
    };
    (link, seen, epoch)
}

#[test]
fn the_setup_is_off_without_a_url_and_strict_with_one() {
    let url = Some("https://router.example/internal/ended-grids");
    assert_eq!(parse_config(None, None, None), Ok(None));
    assert!(
        parse_config(url, Some(TOKEN), Some("box-1"))
            .unwrap()
            .is_some()
    );
    for (url, token, box_id) in [
        (url, None, Some("box-1")),
        (url, Some("short-secret"), Some("box-1")),
        (url, Some(TOKEN), None),
        (Some("http://router.example/"), Some(TOKEN), Some("box-1")),
    ] {
        let error = parse_config(url, token, box_id).unwrap_err();
        assert!(!error.contains("router.example") && !error.contains("secret"));
    }
}

#[tokio::test]
async fn the_whole_list_is_read_page_by_page_or_not_at_all() {
    let page = |id: &str, next: Value, until: u64| {
        (
            200,
            json!({"v": 1, "grids": [grid(id, 1)], "next": next, "refuseSavedUntil": until}),
        )
    };
    let (to, seen, _) = link(vec![page("g1", json!("g1"), 5), page("g2", Value::Null, 9)]);
    let (grids, until) = to.list(7).await.unwrap();
    assert_eq!((grids.len(), until), (2, 9.0));
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0]["account"], "a".repeat(64));
    assert_eq!(
        (&seen[0]["ownerEpoch"], &seen[0]["box"]),
        (&json!(7), &json!("box-1"))
    );
    assert_eq!(seen[0]["bootId"], crate::state::boot_id());
    assert!(seen[0].get("after").is_none());
    assert_eq!(seen[1]["after"], "g1");
    let (to, ..) = link(vec![page("g1", json!("g1"), 5)]);
    assert_eq!(to.list(7).await.unwrap_err(), Failed::Again);
    let (to, ..) = link(vec![(200, json!({"v": 1, "grids": "none"}))]);
    assert_eq!(to.list(7).await.unwrap_err(), Failed::Again);
}

#[tokio::test]
async fn only_the_routers_own_word_ends_an_epoch() {
    for (status, body, failed) in [
        (409, json!({"error": "superseded"}), Failed::Superseded),
        (409, json!({"error": "not-current"}), Failed::Again),
        (409, json!("old code"), Failed::Again),
        (403, json!({"error": "superseded"}), Failed::Again),
        (404, json!({"error": "not-found"}), Failed::Again),
        (507, json!({"error": "full"}), Failed::Again),
        (200, json!({"v": 1, "stored": 2}), Failed::Again),
    ] {
        let (to, ..) = link(vec![(status, body)]);
        assert_eq!(to.report(7, &[grid("g", 0)]).await, Err(failed), "{status}");
    }
}

#[tokio::test]
async fn a_report_is_split_to_fit_and_loses_nothing() {
    let sent: Vec<EndedGrid> = [("many", 200), ("one", 1)]
        .into_iter()
        .chain([("none", 0); 25])
        .map(|(id, stops)| grid(id, stops))
        .collect();
    let split = parts(&sent);
    let stored = |part: &Vec<EndedGrid>| (200, json!({"v": 1, "stored": part.len()}));
    let (to, seen, _) = link(split.iter().map(stored).collect());
    to.report(7, &sent).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), split.len());
    let (mut rows, mut stops) = (0, std::collections::HashSet::new());
    for body in seen.iter() {
        let ended = body["ended"].as_array().unwrap();
        assert!((1..=REPORT_GRIDS).contains(&ended.len()));
        for row in ended {
            assert_eq!(row["account"], "a".repeat(64));
            rows += usize::from(row["id"] == "none");
            if row["id"] == "many" {
                stops.extend(
                    row["stops"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|stop| stop["clientId"].to_string()),
                );
            }
        }
    }
    assert_eq!((rows, stops.len()), (25, 200));
}

/// A server the user has left stops asking and reporting, until it owns the user again.
#[tokio::test]
async fn a_superseded_epoch_is_not_asked_again() {
    let superseded = || (409, json!({"error": "superseded"}));
    let (to, seen, epoch) = link(vec![superseded()]);
    let asked = || seen.lock().unwrap().len();
    let mut state = Over::default();
    assert_eq!(state.may_ask(&to, true), Some(7));
    state.failed(7, &to.list(7).await.unwrap_err());
    assert_eq!((state.may_ask(&to, true), asked()), (None, 1));
    epoch.store(8, Ordering::SeqCst);
    assert_eq!(state.may_ask(&to, true), Some(8));
    assert_eq!(state.may_ask(&to, false), None, "the key isn't here");
    epoch.store(0, Ordering::SeqCst);
    assert_eq!(state.may_ask(&to, true), None, "no lease");
}
