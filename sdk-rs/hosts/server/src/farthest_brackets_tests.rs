use super::*;
use std::sync::Mutex;

const NOW: u64 = 1_800_000_000_000;

type Seen = Arc<Mutex<Vec<(Value, Duration)>>>;

/// A route that answers as the record's RPCs do over `stored` `(label, side, price)` rows: per
/// label the opening's side, folded or read, then the other side, read.
fn route(stored: &[(&str, Side, f64)]) -> (Transport, Seen) {
    let stored: Vec<(String, Side, f64)> = stored
        .iter()
        .map(|(label, side, price)| ((*label).to_owned(), *side, *price))
        .collect();
    answering(move |request| {
        let side = if request["side"] == "long" {
            Side::Long
        } else {
            Side::Short
        };
        let mut records = Vec::new();
        for label in request["labels"].as_array().unwrap() {
            for (asked, fold) in [(side, request["price"].as_f64()), (side.opposite(), None)] {
                let held = stored
                    .iter()
                    .find(|(stored, held_side, _)| label == stored.as_str() && *held_side == asked)
                    .map(|(.., price)| *price);
                let price = match (held, fold) {
                    (Some(held), Some(fold)) if asked == Side::Long => Some(held.min(fold)),
                    (Some(held), Some(fold)) => Some(held.max(fold)),
                    (held, fold) => held.or(fold),
                };
                records.push(json!({"account": label, "symbol": request["symbol"],
                    "side": asked.as_str(), "price": price,
                    "version": if price.is_some() { "2" } else { "0" }, "generation": "0"}));
            }
        }
        (200, json!({ "records": records }))
    })
}

/// Each record followed by a valid read of the other side for its label.
fn paired(records: &[Value]) -> Value {
    let mut out = Vec::new();
    for record in records {
        let other = if record["side"] == "long" {
            "short"
        } else {
            "long"
        };
        out.push(record.clone());
        out.push(
            json!({"account": record["account"], "symbol": record["symbol"], "side": other,
            "price": null, "version": "0", "generation": "0"}),
        );
    }
    json!({ "records": out })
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

fn opening(side: Side, stop: Option<f64>) -> Opening {
    Opening {
        symbol: "BTCUSDT".into(),
        side,
        stop,
    }
}

async fn fold(
    transport: Transport,
    labels: &[String],
    opening: &Opening,
) -> Result<Folded, Unacknowledged> {
    Folder::new(transport)
        .fold("ZW52", "c2ln", labels, opening, NOW + 8_000, NOW)
        .await
}

#[test]
fn a_governed_opening_asks_for_its_market_side_and_farthest_stop() {
    let read = |orders: &[Value]| super::opening(orders);
    let buy =
        |stop: Value| json!({"symbol": "BTCUSDT", "side": "buy", "amount": 1, "stopLoss": stop});
    // Several stops on one side fold their farthest: the record keeps only that.
    assert_eq!(
        read(&[buy(json!(90_000.0)), buy(json!(88_000.0)), buy(Value::Null)]),
        Ok(Some(opening(Side::Long, Some(88_000.0))))
    );
    let sells = [
        json!({"symbol": "BTCUSDT", "side": "sell", "amount": 1, "stopLoss": 110_000.0}),
        json!({"symbol": "BTCUSDT", "side": "sell", "amount": 1, "stopLoss": 112_000.0}),
    ];
    assert_eq!(
        read(&sells),
        Ok(Some(opening(Side::Short, Some(112_000.0))))
    );
    // No stop still asks: the round trip reads the record.
    assert_eq!(
        read(&[json!({"symbol": "BTCUSDT", "side": "buy", "amount": 1})]),
        Ok(Some(opening(Side::Long, None)))
    );
    // A row that is not reduce-only opens whatever else it carries; reduce-only rows open nothing.
    assert_eq!(
        read(&[json!({"symbol": "BTCUSDT", "side": "sell", "size": 1, "reduceOnly": false})]),
        Ok(Some(opening(Side::Short, None)))
    );
    let closes =
        [json!({"symbol": "BTCUSDT", "side": "sell", "reduceOnly": true, "stopLoss": 1.0})];
    assert_eq!(read(&closes), Ok(None));
    assert_eq!(read(&[]), Ok(None));
}

#[test]
fn an_opening_the_box_cannot_read_is_refused_rather_than_sent_unfolded() {
    let order = |side: &str, stop: Value| json!({"symbol": "BTCUSDT", "side": side, "amount": 1, "stopLoss": stop});
    for orders in [
        vec![order("buy", json!(-1.0))],
        vec![order("buy", json!("90000"))],
        vec![order("buy", json!(0.0))],
        vec![order("Buy", json!(90_000.0))],
        vec![json!({"side": "buy", "amount": 1})],
        vec![
            order("buy", json!(90_000.0)),
            order("sell", json!(110_000.0)),
        ],
        vec![
            order("buy", json!(90_000.0)),
            json!({"symbol": "ETHUSDT", "side": "buy", "amount": 1}),
        ],
    ] {
        assert_eq!(
            super::opening(&orders),
            Err(Unacknowledged::Malformed),
            "{orders:?}"
        );
    }
}

#[tokio::test]
async fn every_label_answers_in_one_request_and_the_farthest_record_governs() {
    let (transport, seen) = route(&[
        ("Main", Side::Long, 85_000.0),
        ("Main", Side::Short, 120_000.0),
        ("Phone", Side::Short, 125_000.0),
    ]);
    let folded = fold(
        transport,
        &labels(&["Main", "Phone"]),
        &opening(Side::Long, Some(90_000.0)),
    )
    .await
    .unwrap();
    // `Main` already held a farther stop than this opening carries; the other side is read too.
    assert_eq!(folded.farthest, Some(85_000.0));
    // The other side keeps its own direction: the highest short stop across labels.
    assert_eq!(folded.opposite, Some(125_000.0));
    assert_eq!((folded.labels, folded.side), (2, Side::Long));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one round trip");
    let (request, timeout) = &seen[0];
    assert_eq!(
        *request,
        json!({"envelope": "ZW52", "signature": "c2ln", "symbol": "BTCUSDT", "side": "long",
            "price": 90_000.0, "labels": ["Main", "Phone"]})
    );
    assert_eq!(*timeout, REQUEST_TIMEOUT);
}

#[tokio::test]
async fn a_short_takes_the_highest_stop_across_labels() {
    let (transport, _) = route(&[
        ("Main", Side::Short, 112_000.0),
        ("Phone", Side::Short, 111_000.0),
    ]);
    let folded = fold(
        transport,
        &labels(&["Main", "Phone", "Tab"]),
        &opening(Side::Short, Some(110_000.0)),
    )
    .await
    .unwrap();
    assert_eq!(folded.farthest, Some(112_000.0));
}

#[tokio::test]
async fn an_opening_without_a_stop_reads_the_record_under_every_label() {
    let (transport, seen) = route(&[("Phone", Side::Long, 84_000.0)]);
    let folded = fold(
        transport,
        &labels(&["Main", "Phone"]),
        &opening(Side::Long, None),
    )
    .await
    .unwrap();
    assert_eq!(folded.farthest, Some(84_000.0));
    assert_eq!(seen.lock().unwrap()[0].0["price"], Value::Null);
    let (empty, _) = route(&[]);
    let none = fold(empty, &labels(&["Main"]), &opening(Side::Long, None)).await;
    assert_eq!(none.unwrap().farthest, None);
}

#[tokio::test]
async fn the_request_never_outlives_the_envelope() {
    let (transport, seen) = route(&[]);
    let folder = Folder::new(transport);
    let stop = opening(Side::Long, Some(1.0));
    let short = folder
        .fold("ZW52", "c2ln", &labels(&["Main"]), &stop, NOW + 1_500, NOW)
        .await;
    assert!(short.is_ok());
    assert_eq!(seen.lock().unwrap()[0].1, Duration::from_millis(1_500));
    let expired = folder
        .fold("ZW52", "c2ln", &labels(&["Main"]), &stop, NOW, NOW)
        .await;
    assert_eq!(expired, Err(Unacknowledged::Expired));
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "an expired envelope sends nothing"
    );
}

#[tokio::test]
async fn an_answer_that_does_not_acknowledge_every_label_refuses() {
    let main = labels(&["Main", "Phone"]);
    let record = |account: &str, symbol: &str, side: &str, price: Value| {
        json!({"account": account, "symbol": symbol, "side": side, "price": price,
            "version": "3", "generation": "1"})
    };
    let main_ok = record("Main", "BTCUSDT", "long", json!(90_000.0));
    let phone = |price: Value| record("Phone", "BTCUSDT", "long", price);
    let cases: Vec<(&str, u16, Value)> = vec![
        ("refused", 403, json!({"error": "expired"})),
        (
            "unavailable",
            503,
            json!({"error": "Risk record unavailable"}),
        ),
        (
            "one label missing",
            200,
            paired(std::slice::from_ref(&main_ok)),
        ),
        (
            "an extra record",
            200,
            paired(&[
                main_ok.clone(),
                phone(json!(90_000.0)),
                phone(json!(90_000.0)),
            ]),
        ),
        (
            "labels out of order",
            200,
            paired(&[phone(json!(90_000.0)), main_ok.clone()]),
        ),
        (
            "another label",
            200,
            paired(&[
                main_ok.clone(),
                record("Tab", "BTCUSDT", "long", json!(90_000.0)),
            ]),
        ),
        (
            "another market",
            200,
            paired(&[
                main_ok.clone(),
                record("Phone", "ETHUSDT", "long", json!(90_000.0)),
            ]),
        ),
        (
            "the other side",
            200,
            paired(&[
                main_ok.clone(),
                record("Phone", "BTCUSDT", "short", json!(90_000.0)),
            ]),
        ),
        (
            "a record nearer than the fold",
            200,
            paired(&[main_ok.clone(), phone(json!(95_000.0))]),
        ),
        (
            "no price after a fold",
            200,
            paired(&[main_ok.clone(), phone(Value::Null)]),
        ),
        (
            "a negative price",
            200,
            paired(&[main_ok.clone(), phone(json!(-1.0))]),
        ),
        (
            "a counter that is not a decimal",
            200,
            paired(&[
                main_ok.clone(),
                json!({"account": "Phone", "symbol": "BTCUSDT", "side": "long",
                "price": 90_000.0, "version": 1, "generation": "0"}),
            ]),
        ),
        (
            "a fold with no version",
            200,
            paired(&[
                main_ok.clone(),
                json!({"account": "Phone", "symbol": "BTCUSDT", "side": "long",
                "price": 90_000.0, "version": "0", "generation": "0"}),
            ]),
        ),
        ("not a record list", 200, json!({"ok": true})),
        (
            "the other side's read with no price at all",
            200,
            json!({"records": [main_ok.clone(),
                {"account": "Main", "symbol": "BTCUSDT", "side": "short",
                    "version": "0", "generation": "0"},
                phone(json!(90_000.0)),
                {"account": "Phone", "symbol": "BTCUSDT", "side": "short", "price": null,
                    "version": "0", "generation": "0"}]}),
        ),
        (
            "the other side folded rather than read for the right label",
            200,
            json!({"records": [main_ok.clone(),
                {"account": "Main", "symbol": "BTCUSDT", "side": "long", "price": null,
                    "version": "0", "generation": "0"},
                phone(json!(90_000.0)),
                {"account": "Phone", "symbol": "BTCUSDT", "side": "short", "price": null,
                    "version": "0", "generation": "0"}]}),
        ),
    ];
    for (case, status, answer) in cases {
        let expected = if status == 200 {
            Unacknowledged::Malformed
        } else {
            Unacknowledged::Status(status)
        };
        let (transport, _) = answering(move |_| (status, answer.clone()));
        let answer = fold(transport, &main, &opening(Side::Long, Some(90_000.0))).await;
        assert_eq!(answer, Err(expected), "{case}");
    }
    // A short fold answered with a lower stop is nearer, not farther.
    let (transport, _) = answering(|_| {
        (
            200,
            paired(&[
                json!({"account": "Main", "symbol": "BTCUSDT", "side": "short",
            "price": 109_000.0, "version": "2", "generation": "0"}),
            ]),
        )
    });
    let short = fold(
        transport,
        &labels(&["Main"]),
        &opening(Side::Short, Some(110_000.0)),
    )
    .await;
    assert_eq!(short, Err(Unacknowledged::Malformed));

    let failing: Transport = Arc::new(|_, _| Box::pin(async { Err(()) }));
    let answer = fold(failing, &main, &opening(Side::Long, Some(1.0))).await;
    assert_eq!(answer, Err(Unacknowledged::Transport));
}

#[tokio::test(start_paused = true)]
async fn a_route_that_never_answers_times_out() {
    let hanging: Transport = Arc::new(|_, _| Box::pin(std::future::pending()));
    let answer = fold(hanging, &labels(&["Main"]), &opening(Side::Long, Some(1.0))).await;
    assert_eq!(answer, Err(Unacknowledged::Timeout));
}

#[tokio::test]
async fn labels_the_route_would_refuse_refuse_before_any_request() {
    let (transport, seen) = route(&[]);
    let folder = Folder::new(transport);
    let send = |labels: Vec<String>| {
        let folder = &folder;
        async move {
            let stop = opening(Side::Long, Some(1.0));
            folder
                .fold("ZW52", "c2ln", &labels, &stop, NOW + 5_000, NOW)
                .await
        }
    };
    assert_eq!(send(Vec::new()).await, Err(Unacknowledged::NoLabels));
    let many: Vec<String> = (0..=MAX_LABELS).map(|n| format!("label {n}")).collect();
    assert_eq!(send(many).await, Err(Unacknowledged::TooManyLabels));
    let long = "x".repeat(ACCOUNT_MAX + 1);
    assert_eq!(send(vec![long]).await, Err(Unacknowledged::Malformed));
    assert!(seen.lock().unwrap().is_empty());
    // Characters, not bytes: the route itself refuses what its UTF-16 count does not admit.
    let wide = "é".repeat(ACCOUNT_MAX);
    assert!(send(vec![wide]).await.is_ok());
    assert!(send(vec!["😀".repeat(ACCOUNT_MAX)]).await.is_ok());
    let astral = "😀".repeat(ACCOUNT_MAX + 1);
    assert_eq!(send(vec![astral]).await, Err(Unacknowledged::Malformed));
}

#[test]
fn the_route_must_be_https_with_a_visible_bearer() {
    let https = Some("https://app.tealstreet.io/api/enforced-risk/box-fold");
    assert!(parse_config(https, Some("t0k")).is_some());
    assert!(parse_config(Some("http://127.0.0.1:3000/x"), Some("t0k")).is_some());
    assert!(parse_config(Some("http://app.tealstreet.io/x"), Some("t0k")).is_none());
    assert!(parse_config(Some("https://u:p@app.tealstreet.io/x"), Some("t0k")).is_none());
    assert!(parse_config(https, Some("has space")).is_none());
    assert!(parse_config(https, None).is_none());
    assert!(parse_config(None, Some("t0k")).is_none());
}

#[test]
fn the_journal_fields_measure_the_round_trip_and_name_no_label_or_price() {
    let folded = Ok(Folded {
        symbol: "BTCUSDT".into(),
        side: Side::Long,
        farthest: Some(85_000.0),
        opposite: None,
        labels: 2,
        round_trip: Duration::from_micros(41_250),
    });
    let fields = Value::Object(audit_fields(
        &folded,
        true,
        2,
        Duration::from_micros(41_900),
    ));
    assert_eq!(
        fields,
        json!({"op": "automation.bracketFold", "fold": true, "labels": 2,
            "round_trip_us": 41_250, "elapsed_us": 41_900})
    );
    let refused = audit_fields(
        &Err(Unacknowledged::Status(503)),
        false,
        1,
        Duration::from_millis(3),
    );
    assert_eq!(
        Value::Object(refused),
        json!({"op": "automation.bracketFold", "fold": false, "labels": 1, "cause": "status",
            "status": 503, "elapsed_us": 3_000})
    );
}
