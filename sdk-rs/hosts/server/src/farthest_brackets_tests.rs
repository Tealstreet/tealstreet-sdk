use super::*;
use std::sync::Mutex;

const NOW: u64 = 1_800_000_000_000;

type Seen = Arc<Mutex<Vec<(Value, Duration)>>>;

/// A route that folds as `fn_fold_enforced_risk_farthest_bracket` does over `stored` prices.
fn route(stored: &[(&str, &str, Side, f64)]) -> (Transport, Seen) {
    let stored: Vec<_> = stored
        .iter()
        .map(|(account, symbol, side, price)| {
            ((*account).to_owned(), (*symbol).to_owned(), *side, *price)
        })
        .collect();
    answering(move |request| {
        let records: Vec<Value> = request["folds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fold| {
                let side = if fold["side"] == "long" {
                    Side::Long
                } else {
                    Side::Short
                };
                let price = fold["price"].as_f64().unwrap();
                let held = stored.iter().find(|(account, symbol, held_side, _)| {
                    fold["account"] == account.as_str()
                        && fold["symbol"] == symbol.as_str()
                        && *held_side == side
                });
                let price = match held {
                    Some((.., held)) if side == Side::Long => held.min(price),
                    Some((.., held)) => held.max(price),
                    None => price,
                };
                json!({"account": fold["account"], "symbol": fold["symbol"], "side": fold["side"],
                    "price": price, "version": "2", "generation": "0"})
            })
            .collect();
        (200, json!({ "records": records }))
    })
}

fn answering(answer: impl Fn(&Value) -> (u16, Value) + Send + Sync + 'static) -> (Transport, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let transport: Transport = Arc::new(move |body, timeout| {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let (status, answer) = answer(&request);
        log.lock().unwrap().push((request, timeout));
        Box::pin(async move { Ok((status, serde_json::to_vec(&answer).unwrap())) })
    });
    (transport, seen)
}

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn long_stop(price: f64) -> Vec<Bracket> {
    vec![Bracket {
        symbol: "BTCUSDT".into(),
        side: Side::Long,
        price,
    }]
}

async fn fold(
    transport: Transport,
    labels: &[String],
    brackets: &[Bracket],
) -> Result<Folded, Unacknowledged> {
    Folder::new(transport)
        .fold("ZW52", "c2ln", labels, brackets, NOW + 8_000, NOW)
        .await
}

#[test]
fn a_governed_opening_folds_each_stop_its_opening_orders_carry() {
    let orders = [
        json!({"symbol": "BTCUSDT", "side": "buy", "amount": 1, "stopLoss": 90_000.0}),
        json!({"symbol": "BTCUSDT", "side": "sell", "amount": 1, "stopLoss": 110_000.0}),
        // reduce-only and stop-less orders open nothing to guard
        json!({"symbol": "BTCUSDT", "side": "sell", "amount": 1, "reduceOnly": true, "stopLoss": 80_000.0}),
        json!({"symbol": "ETHUSDT", "side": "buy", "amount": 1}),
        // the same stop twice is one fold
        json!({"symbol": "BTCUSDT", "side": "buy", "amount": 2, "stopLoss": 90_000.0}),
        // an unreadable stop is no bracket: the venue refuses it, and a fold of it would be refused
        json!({"symbol": "BTCUSDT", "side": "buy", "amount": 1, "stopLoss": -1.0}),
    ];
    assert_eq!(
        brackets(&orders),
        vec![
            Bracket {
                symbol: "BTCUSDT".into(),
                side: Side::Long,
                price: 90_000.0
            },
            Bracket {
                symbol: "BTCUSDT".into(),
                side: Side::Short,
                price: 110_000.0
            },
        ]
    );
}

#[tokio::test]
async fn every_label_folds_in_one_request_and_the_farthest_record_governs() {
    let (transport, seen) = route(&[("Main", "BTCUSDT", Side::Long, 85_000.0)]);
    let folded = fold(transport, &labels(&["Main", "Phone"]), &long_stop(90_000.0))
        .await
        .unwrap();
    // `Main` already held a farther stop than this opening carries.
    assert_eq!(
        folded.farthest,
        vec![Farthest {
            symbol: "BTCUSDT".into(),
            side: Side::Long,
            price: 85_000.0
        }]
    );
    assert_eq!(folded.labels, 2);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one round trip");
    let (request, timeout) = &seen[0];
    assert_eq!(
        *request,
        json!({"envelope": "ZW52", "signature": "c2ln", "folds": [
            {"account": "Main", "symbol": "BTCUSDT", "side": "long", "price": 90_000.0},
            {"account": "Phone", "symbol": "BTCUSDT", "side": "long", "price": 90_000.0},
        ]})
    );
    assert_eq!(*timeout, REQUEST_TIMEOUT);
}

#[tokio::test]
async fn the_fold_never_outlives_the_envelope() {
    let (transport, seen) = route(&[]);
    let folder = Folder::new(transport);
    let short = folder
        .fold(
            "ZW52",
            "c2ln",
            &labels(&["Main"]),
            &long_stop(1.0),
            NOW + 1_500,
            NOW,
        )
        .await;
    assert!(short.is_ok());
    assert_eq!(seen.lock().unwrap()[0].1, Duration::from_millis(1_500));
    let expired = folder
        .fold(
            "ZW52",
            "c2ln",
            &labels(&["Main"]),
            &long_stop(1.0),
            NOW,
            NOW,
        )
        .await;
    assert_eq!(expired, Err(Unacknowledged::Expired));
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "an expired envelope sends nothing"
    );
}

#[tokio::test]
async fn a_fold_the_route_did_not_acknowledge_refuses() {
    let main = labels(&["Main", "Phone"]);
    let record = |account: &str, price: f64| {
        json!({"account": account, "symbol": "BTCUSDT", "side": "long", "price": price,
            "version": "3", "generation": "1"})
    };
    let cases: Vec<(&str, u16, Value, Unacknowledged)> = vec![
        (
            "refused",
            403,
            json!({"error": "expired"}),
            Unacknowledged::Status(403),
        ),
        (
            "unavailable",
            503,
            json!({"error": "Risk record unavailable"}),
            Unacknowledged::Status(503),
        ),
        (
            "one label missing",
            200,
            json!({"records": [record("Main", 90_000.0)]}),
            Unacknowledged::Malformed,
        ),
        (
            "labels out of order",
            200,
            json!({"records": [record("Phone", 90_000.0), record("Main", 90_000.0)]}),
            Unacknowledged::Malformed,
        ),
        (
            "a record nearer than the fold",
            200,
            json!({"records": [record("Main", 90_000.0), record("Phone", 95_000.0)]}),
            Unacknowledged::Malformed,
        ),
        (
            "no price",
            200,
            json!({"records": [record("Main", 90_000.0), {"account": "Phone", "symbol": "BTCUSDT",
                "side": "long", "price": null, "version": "1", "generation": "0"}]}),
            Unacknowledged::Malformed,
        ),
        (
            "a counter that is not a decimal",
            200,
            json!({"records": [record("Main", 90_000.0), {"account": "Phone", "symbol": "BTCUSDT",
                "side": "long", "price": 90_000.0, "version": 1, "generation": "0"}]}),
            Unacknowledged::Malformed,
        ),
        (
            "not a record list",
            200,
            json!({"ok": true}),
            Unacknowledged::Malformed,
        ),
    ];
    for (case, status, answer, cause) in cases {
        let (transport, _) = answering(move |_| (status, answer.clone()));
        assert_eq!(
            fold(transport, &main, &long_stop(90_000.0)).await,
            Err(cause),
            "{case}"
        );
    }

    let failing: Transport = Arc::new(|_, _| Box::pin(async { Err(()) }));
    assert_eq!(
        fold(failing, &main, &long_stop(1.0)).await,
        Err(Unacknowledged::Transport)
    );
}

#[tokio::test(start_paused = true)]
async fn a_route_that_never_answers_times_out() {
    let hanging: Transport = Arc::new(|_, _| Box::pin(std::future::pending()));
    assert_eq!(
        fold(hanging, &labels(&["Main"]), &long_stop(1.0)).await,
        Err(Unacknowledged::Timeout)
    );
}

#[tokio::test]
async fn labels_the_route_would_refuse_refuse_before_any_request() {
    let (transport, seen) = route(&[]);
    let folder = Folder::new(transport);
    let send = |labels: Vec<String>| {
        let folder = &folder;
        async move {
            folder
                .fold("ZW52", "c2ln", &labels, &long_stop(1.0), NOW + 5_000, NOW)
                .await
        }
    };
    assert_eq!(send(Vec::new()).await, Err(Unacknowledged::NoLabels));
    let many: Vec<String> = (0..=MAX_LABELS).map(|n| format!("label {n}")).collect();
    assert_eq!(send(many).await, Err(Unacknowledged::TooManyLabels));
    assert_eq!(
        send(vec!["x".repeat(ACCOUNT_MAX + 1)]).await,
        Err(Unacknowledged::Malformed)
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_route_must_be_https_with_a_visible_bearer() {
    assert!(
        parse_config(
            Some("https://app.tealstreet.io/api/enforced-risk/box-fold"),
            Some("t0k")
        )
        .is_some()
    );
    assert!(parse_config(Some("http://127.0.0.1:3000/x"), Some("t0k")).is_some());
    assert!(parse_config(Some("http://app.tealstreet.io/x"), Some("t0k")).is_none());
    assert!(parse_config(Some("https://u:p@app.tealstreet.io/x"), Some("t0k")).is_none());
    assert!(parse_config(Some("https://app.tealstreet.io/x"), Some("has space")).is_none());
    assert!(parse_config(Some("https://app.tealstreet.io/x"), None).is_none());
    assert!(parse_config(None, Some("t0k")).is_none());
}

#[test]
fn the_journal_line_measures_the_round_trip_and_names_no_label_or_price() {
    let folded = Ok(Folded {
        farthest: vec![Farthest {
            symbol: "BTCUSDT".into(),
            side: Side::Long,
            price: 85_000.0,
        }],
        labels: 2,
        round_trip: Duration::from_micros(41_250),
    });
    let fields = Value::Object(audit_fields(&folded, 2, Duration::from_micros(41_900)));
    assert_eq!(
        fields,
        json!({"op": "automation.bracketFold", "folds": 2, "labels": 2,
            "round_trip_us": 41_250, "elapsed_us": 41_900})
    );
    let refused = Value::Object(audit_fields(
        &Err(Unacknowledged::Status(503)),
        1,
        Duration::from_millis(3),
    ));
    assert_eq!(
        refused,
        json!({"op": "automation.bracketFold", "folds": 1, "cause": "status", "status": 503,
            "elapsed_us": 3_000})
    );
}
