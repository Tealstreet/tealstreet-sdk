use super::*;

fn pending(session: &mut Session, name: &str) {
    session.start_verification(name.into(), std::future::pending());
}

fn topic(name: &str, symbol: &str, interval: &str) -> AccountMsg {
    AccountMsg {
        account_name: Some(name.into()),
        op: "subscribeOHLCV".into(),
        data: json!({"symbol":symbol,"interval":interval}),
    }
}

fn refusal(sent: &mut crate::out::Receiver, reason: &str) {
    let value: Value = serde_json::from_str(&sent.try_recv().expect("typed refusal")).unwrap();
    assert_eq!(value["d"]["data"][1]["sessionRefused"], true);
    assert_eq!(value["d"]["data"][1]["reason"], reason);
    assert_eq!(value["d"]["data"][1]["outcome"], "notSent");
}

fn early_lines(capture: crate::state::log_capture::Capture) -> Vec<String> {
    capture
        .finish()
        .into_iter()
        .filter(|line| line.contains("early subscriptions socket"))
        .collect()
}

#[tokio::test]
async fn topics_require_a_pending_or_admitted_label() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    session.msg(topic("acct", "BTCUSDT", "1m")).await;
    assert!(session.early.is_empty());
    refusal(&mut sent, "not-admitted");
    pending(&mut session, "acct");
    session.msg(topic("acct", "BTCUSDT", "1m")).await;
    assert_eq!(session.early["acct"].len(), 1);
    assert!(sent.try_recv().is_err());
    session.close();
}

#[tokio::test]
async fn early_names_are_bounded_across_pending_inits() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    for index in 0..=64 {
        let name = format!("account-{index}");
        pending(&mut session, &name);
        session.msg(topic(&name, "BTCUSDT", "1m")).await;
    }
    assert_eq!(session.early.len(), 64);
    refusal(&mut sent, "early-names-limit");
    session.drop_early("account-0");
    session.msg(topic("account-64", "BTCUSDT", "1m")).await;
    assert_eq!(session.early.len(), 64);
    assert!(session.early.contains_key("account-64"));
    session.close();
}

#[tokio::test]
async fn early_bytes_are_bounded_across_names_and_reclaimed_on_drop() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    let symbol = "s".repeat(256);
    let interval = "i".repeat(32);
    for index in 0..32 {
        let name = format!("account-{index}");
        pending(&mut session, &name);
        for _ in 0..64 {
            session.msg(topic(&name, &symbol, &interval)).await;
            if let Ok(text) = sent.try_recv() {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["d"]["data"][1]["reason"], "early-bytes-limit");
                let bytes: usize = session
                    .early
                    .iter()
                    .map(|(name, topics)| {
                        name.len()
                            + topics
                                .iter()
                                .map(|topic| {
                                    topic.op.len()
                                        + topic.symbol.len()
                                        + topic.interval.as_ref().map_or(0, String::len)
                                })
                                .sum::<usize>()
                    })
                    .sum();
                assert!(bytes <= 256 * 1024);
                session.drop_early("account-0");
                session.msg(topic(&name, &symbol, &interval)).await;
                assert!(
                    sent.try_recv().is_err(),
                    "dropping a queue restores its byte budget"
                );
                session.close();
                return;
            }
        }
    }
    panic!("the socket byte budget must refuse before all queues fill");
}

#[tokio::test]
async fn early_topic_overflow_refuses_without_replacing_accepted_topics() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    pending(&mut session, "acct");
    for index in 0..=64 {
        session
            .msg(topic("acct", &format!("symbol-{index}"), "1m"))
            .await;
    }
    assert_eq!(session.early["acct"].len(), 64);
    assert_eq!(session.early["acct"][0].symbol, "symbol-0");
    refusal(&mut sent, "early-topics-limit");
    session.close();
}

async fn field_limit(name: &str, symbol: &str, interval: &str, reason: &str) {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    pending(&mut session, name);
    session.msg(topic(name, symbol, interval)).await;
    assert!(session.early.is_empty());
    refusal(&mut sent, reason);
    session.close();
}

#[tokio::test]
async fn topic_names_have_a_byte_limit() {
    field_limit(&"n".repeat(513), "BTCUSDT", "1m", "name-too-long").await;
}

#[tokio::test]
async fn topic_symbols_have_a_byte_limit() {
    field_limit("acct", &"s".repeat(257), "1m", "symbol-too-long").await;
}

#[tokio::test]
async fn topic_intervals_have_a_byte_limit() {
    field_limit("acct", "BTCUSDT", &"i".repeat(33), "interval-too-long").await;
}

#[tokio::test]
async fn init_names_have_a_byte_limit() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    let mut init = acct_init();
    init.account_name = "名".repeat(171);
    session.init(init).await.unwrap();
    assert!(session.registration_outputs.is_empty());
    refusal(&mut sent, "name-too-long");
    session.close();
}

#[tokio::test]
async fn unsupported_inits_keep_no_registration_outputs() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    for index in 0..100 {
        let init = InitPayload {
            account_name: format!("account-{index}"),
            exchange_name: "unsupported-venue".into(),
            ..Default::default()
        };
        session.init(init).await.unwrap();
        assert!(session.registration_outputs.is_empty());
        let value: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(value["d"]["data"][1]["kind"], "unsupported");
    }
    session.close();
}

#[tokio::test]
async fn supported_refused_inits_have_a_total_registration_bound() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    for index in 0..=128 {
        let init = InitPayload {
            account_name: format!("account-{index}"),
            exchange_name: "bybit".into(),
            signing_mode: Some("delegated".into()),
            ..Default::default()
        };
        session.init(init).await.unwrap();
        if index == 128 {
            refusal(&mut sent, "registration-limit");
        } else {
            while sent.try_recv().is_ok() {}
        }
    }
    assert_eq!(session.registration_outputs.len(), 128);
    session
        .init(InitPayload {
            account_name: "account-0".into(),
            exchange_name: "bybit".into(),
            signing_mode: Some("delegated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    while let Ok(text) = sent.try_recv() {
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(value["d"]["data"][1]["reason"], "registration-limit");
    }
    session
        .handle(r#"{"t":"dispose","d":{"accountName":"account-0"}}"#)
        .await
        .unwrap();
    refusal(&mut sent, "not-admitted");
    session
        .init(InitPayload {
            account_name: "account-128".into(),
            exchange_name: "bybit".into(),
            signing_mode: Some("delegated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(session.registration_outputs.len(), 128);
    assert!(session.registration_outputs.contains_key("account-128"));
    session.close();
}

#[tokio::test]
async fn wire_limits_leave_the_socket_responsive() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    for (op, field, length, reason) in [
        ("subscribeOrderBook", "symbol", 257, "symbol-too-long"),
        ("subscribeOHLCV", "interval", 33, "interval-too-long"),
    ] {
        let mut data = json!({"symbol":"BTCUSDT","interval":"1m"});
        data[field] = "x".repeat(length).into();
        session
            .handle(&json!({"t":"msg","d":{"op":op,"accountName":"acct","data":data}}).to_string())
            .await
            .unwrap();
        refusal(&mut sent, reason);
        session.handle(r#"{"t":"ping"}"#).await.unwrap();
        let pong: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(pong["t"], "pong");
    }
    assert!(session.early.is_empty());
    session.close();
}

#[tokio::test]
async fn exact_field_limits_accept_pending_topics_and_dispose_reclaims_them() {
    let (mut session, mut sent) = user_session(crate::accounts::tests::registry(), "a");
    let name = "名".repeat(170) + "ab";
    pending(&mut session, &name);
    session
        .msg(topic(&name, &"s".repeat(256), &"i".repeat(32)))
        .await;
    assert_eq!(session.early[&name].len(), 1);
    assert!(sent.try_recv().is_err());
    session
        .handle(&json!({"t":"dispose","d":{"accountName":name}}).to_string())
        .await
        .unwrap();
    assert!(session.early.is_empty());
    assert!(session.pending_verifications.is_empty());
    refusal(&mut sent, "not-admitted");
    session.close();
}

#[tokio::test(start_paused = true)]
async fn early_journal_keeps_first_and_periodic_counts_per_socket() {
    let capture = crate::state::log_capture::capture();
    let (mut session, _sent) = user_session(crate::accounts::tests::registry(), "a");
    pending(&mut session, "acct");
    for _ in 0..20 {
        session.queue_early(
            "acct",
            Session::topic_of(&topic("acct", "BTCUSDT", "1m")).unwrap(),
        );
    }
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    session.queue_early(
        "acct",
        Session::topic_of(&topic("acct", "BTCUSDT", "1m")).unwrap(),
    );
    let lines = early_lines(capture);
    assert_eq!(lines.len(), 2, "one initial line and one periodic summary");
    assert!(lines[0].contains("queued=1"));
    assert!(lines[1].contains("queued=20"));
    assert!(!lines.iter().any(|line| line.contains("BTCUSDT")));
    session.close();
}

#[tokio::test(start_paused = true)]
async fn early_journal_counters_are_socket_local_and_flush_at_close() {
    let capture = crate::state::log_capture::capture();
    let (mut first, _first_sent) = user_session(crate::accounts::tests::registry(), "a");
    let (mut second, _second_sent) = user_session(crate::accounts::tests::registry(), "a");
    for session in [&mut first, &mut second] {
        pending(session, "acct");
        session.msg(topic("acct", "BTCUSDT", "1m")).await;
        session.msg(topic("acct", "BTCUSDT", "1m")).await;
    }
    first.close();
    second.close();
    let lines = early_lines(capture);
    assert_eq!(lines.len(), 4);
    assert!(lines.iter().all(|line| line.contains("queued=1")));
}
