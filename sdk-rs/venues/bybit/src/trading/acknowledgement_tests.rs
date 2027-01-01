use super::*;

#[test]
fn create_batch_scope_matches_the_original_serde_decoder() {
    fn original(body: &str) -> Option<Vec<(String, String, Option<i64>)>> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Target {
            symbol: String,
            side: String,
            #[allow(dead_code)]
            reduce_only: Option<bool>,
            position_idx: Option<i64>,
        }
        #[derive(serde::Deserialize)]
        struct Batch {
            #[serde(rename = "request")]
            orders: Vec<Target>,
        }
        let batch: Batch = serde_json::from_str(body).ok()?;
        if batch.orders.is_empty() {
            return None;
        }
        Some(
            batch
                .orders
                .into_iter()
                .map(|row| (row.symbol, row.side, row.position_idx))
                .collect(),
        )
    }
    let row = r#"{"symbol":"BTCUSDT","side":"Sell","reduceOnly":true}"#;
    let mut bodies = vec![
        format!(r#"{{"request":[{row}]}}"#),
        format!(r#"{{"request":[{row},{row}],"ignored":{{"request":null}}}}"#),
        format!(r#"{{"ignored":1,"ignored":2,"request":[{row}]}}"#),
        r#"{"request":[{"symbol":"BTC\u0055SDT","side":"S\u0065ll","reduceOnly":true}]}"#.into(),
        format!(r#"{{"re\u0071uest":[{row}]}}"#),
        format!("[[{row}]]"),
        r#"{"request":[["BTCUSDT","Sell",true]]}"#.into(),
        r#"[[["BTCUSDT","Sell",true]]]"#.into(),
        r#"{"request":[{"symbol":"BTCUSDT","side":"Sell"}]}"#.into(),
        r#"{"request":[["BTCUSDT","Sell",false]]}"#.into(),
        r#"{"request":[["BTCUSDT","Sell",null]]}"#.into(),
        r#"{"request":[]}"#.into(),
        r#"{"request":null}"#.into(),
        r#"{"request":[["BTCUSDT","Sell"]]}"#.into(),
        r#"{"request":[["BTCUSDT","Sell",true,0]]}"#.into(),
        r#"{"request":[["BTCUSDT","Sell",true,null]]}"#.into(),
        r#"{"request":[["BTCUSDT","Sell",true,1,2]]}"#.into(),
        format!(r#"{{"request":[{row}],"request":[{row}]}}"#),
        r#"{"request":[{"symbol":"BTCUSDT","symbol":"ETHUSDT","side":"Sell","reduceOnly":true}]}"#.into(),
        r#"{"request":[{"symbol":"BTCUSDT","side":"Sell","reduceOnly":null,"reduceOnly":true}]}"#.into(),
        r#"{"request":[{"symbol":"BTCUSDT","side":"Sell","reduceOnly":true,"reduce\u004fnly":true}]}"#.into(),
        "null".into(), "{}".into(), "{".into(),
    ];
    for value in ["false", "null", "1", r#""true""#, "{}", "[]"] {
        bodies.push(format!(
            r#"{{"request":[{{"symbol":"BTCUSDT","side":"Sell","reduceOnly":{value}}}]}}"#
        ));
    }
    for value in ["0", "1", "2", "null", "1.5", r#""1""#, "true", "-1"] {
        bodies.push(format!(
            r#"{{"request":[{{"symbol":"BTCUSDT","side":"Sell","positionIdx":{value}}}]}}"#
        ));
    }
    bodies.push(
        r#"{"request":[{"symbol":"BTCUSDT","side":"Sell","positionIdx":1,"positionIdx":2}]}"#
            .into(),
    );
    for field in ["symbol", "side"] {
        for value in ["null", "1", "true", "[]", "{}"] {
            bodies.push(format!(r#"{{"request":[{row}]}}"#).replace(
                &format!(
                    r#""{field}":"{}""#,
                    if field == "symbol" { "BTCUSDT" } else { "Sell" }
                ),
                &format!(r#""{field}":{value}"#),
            ));
        }
    }
    bodies.push(format!(r#"{{"request":[{}]}}"#, vec![row; 501].join(",")));
    for body in bodies {
        assert_eq!(batch_targets(&body), original(&body), "{body}");
    }
}

fn refused(body: &str) -> Option<(i64, String)> {
    match answer(body) {
        Ok(Answer::Refused { code, message, .. }) => Some((code, message)),
        _ => None,
    }
}

fn success(body: &str) -> (Option<&RawValue>, Option<&RawValue>) {
    match answer(body).unwrap() {
        Answer::Success { result, ext } => (result, ext),
        refused => panic!("expected success, got {refused:?}"),
    }
}

#[test]
fn create_peer_cascade_matches_requested_echoes_without_guessing_among_new_rows() {
    let body = r#"{"retCode":0,"result":{"list":[
        {"orderId":"new-b","orderLinkId":"caller-b"},
        {"orderId":"peer","orderLinkId":"old-peer"},
        {"orderId":"new-a","orderLinkId":"caller-a"}]},
        "retExtInfo":{"list":[{"code":0},{"code":0},{"code":0}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        created_rows(
            result,
            ext,
            &[Some("caller-a"), Some("caller-b")],
            &peer_on(&[0, 1])
        ),
        Ok(vec![
            Row::Accepted("new-a".into()),
            Row::Accepted("new-b".into())
        ])
    );
    assert_eq!(
        created_rows(result, ext, &[None, None], &peer_on(&[0, 1])),
        Err(Malformed)
    );
    for response in [
        body.replace("old-peer", "caller-a"),
        body.replace("new-b", "new-a"),
        body.replace("\"code\":0", "\"code\":110007"),
        body.replace("\"orderId\":\"peer\"", "\"orderId\":\"foreign\""),
    ] {
        let (result, ext) = success(&response);
        assert_eq!(
            created_rows(
                result,
                ext,
                &[Some("caller-a"), Some("caller-b")],
                &peer_on(&[0, 1])
            ),
            Err(Malformed),
            "{response}"
        );
    }
}

/// Cancel-batch rows for an answer that names no order beyond its targets.
fn cancelled(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    targets: &[&str],
) -> Result<Vec<Row>, Malformed> {
    cancelled_rows(result, ext, targets).map(|cancelled| {
        assert_eq!(cancelled.foreign.len(), 0);
        cancelled.rows
    })
}

#[test]
fn the_envelope_needs_an_exact_integer_code_and_an_object_or_absent_result() {
    assert_eq!(
        refused(r#"{"retCode":10001,"retMsg":"params error"}"#),
        Some((10001, "params error".into()))
    );
    assert_eq!(
        refused(r#"{"retCode":"10004","retMsg":"error sign"}"#),
        Some((10004, "error sign".into()))
    );
    assert!(success(r#"{"retCode":0,"retMsg":"OK"}"#).0.is_none());
    for body in [
        r#"[0,"OK",{}]"#,
        r#"{"retCode":0,"result":[]}"#,
        r#"{"retCode":0,"result":null}"#,
        r#"{"retCode":0.0,"result":{}}"#,
        r#"{"retCode":10001.5,"retMsg":"x"}"#,
        r#"{"retMsg":"OK","result":{}}"#,
        r#"{"retCode":0,"result":{},"retExtInfo":[]}"#,
        "<html>",
        "",
    ] {
        assert!(matches!(answer(body), Err(Malformed)), "{body}");
    }
}

#[test]
fn a_single_identity_needs_its_bounded_id_and_consistent_echoes() {
    let (result, _) = success(r#"{"retCode":0,"result":{"orderId":"n1","orderLinkId":"c1"}}"#);
    assert_eq!(created(result, Some("c1")), Ok("n1".into()));
    assert_eq!(created(result, Some("other")), Err(Malformed));
    // A single create names one order; an unrequested echo is harmless.
    assert_eq!(created(result, None), Ok("n1".into()));
    let (bare, _) = success(r#"{"retCode":0,"result":{"orderId":"n1"}}"#);
    assert_eq!(created(bare, Some("c1")), Ok("n1".into()));
    assert_eq!(targeted(result, "n1"), Ok(()));
    assert_eq!(targeted(result, "n2"), Err(Malformed));
    let (empty, _) = success(r#"{"retCode":0,"result":{"orderId":"","orderLinkId":"c1"}}"#);
    assert_eq!(created(empty, Some("c1")), Err(Malformed));
    let (none, _) = success(r#"{"retCode":0,"result":{}}"#);
    assert_eq!(created(none, None), Err(Malformed));
    assert_eq!(created(None, None), Err(Malformed));
    let long = format!(
        r#"{{"retCode":0,"result":{{"orderId":"{}"}}}}"#,
        "n".repeat(1025)
    );
    let (long, _) = success(&long);
    assert_eq!(created(long, None), Err(Malformed));
}

fn peer_on(rows: &[usize]) -> [CreatePeer; 1] {
    [CreatePeer {
        id: "peer".into(),
        rows: rows.to_vec(),
    }]
}

#[test]
fn a_peer_resize_needs_an_accepted_caller_row() {
    let body = r#"{"retCode":0,"result":{"list":[
        {"orderId":"n1","orderLinkId":"c1"},{"orderId":"","orderLinkId":"c2"},
        {"orderId":"peer","orderLinkId":""}]},
        "retExtInfo":{"list":[{"code":0},{"code":110007,"msg":"no balance"},{"code":0}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        created_rows(result, ext, &[Some("c1"), Some("c2")], &peer_on(&[0, 1])),
        Ok(vec![
            Row::Accepted("n1".into()),
            Row::Refused {
                code: 110007,
                message: "no balance".into()
            }
        ])
    );
    assert_eq!(
        created_rows(result, ext, &[Some("c1"), Some("c2")], &peer_on(&[1])),
        Err(Malformed),
        "only the refused row shares the peer's symbol and side"
    );
    let body = r#"{"retCode":0,"result":{"list":[
        {"orderId":"","orderLinkId":""},{"orderId":"peer","orderLinkId":""}]},
        "retExtInfo":{"list":[{"code":110007,"msg":"no balance"},{"code":0}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        created_rows(result, ext, &[None], &peer_on(&[0])),
        Err(Malformed),
        "a refused order cannot have resized a peer"
    );
}

/// Recorded 2026-12-28 with its IDs replaced (TEAL-1350): a close split in four, beside four resting
/// orders that it resized. Every row lacks the client ID.
#[test]
fn unnamed_rows_beside_known_peers_are_ours_in_order_only_when_none_is_left_over() {
    let sent = [None; 4];
    let peers = |ids: &[&str]| -> Vec<CreatePeer> {
        ids.iter()
            .map(|id| CreatePeer {
                id: (*id).into(),
                rows: vec![0, 1, 2, 3],
            })
            .collect()
    };
    let known = ["p1", "p2", "p3", "p4"];
    let body = r#"{"retCode":0,"result":{"list":[
        {"orderId":"p1","orderLinkId":""},{"orderId":"p2","orderLinkId":""},
        {"orderId":"p3","orderLinkId":""},{"orderId":"p4","orderLinkId":""},
        {"orderId":"new","orderLinkId":""},{"orderId":"","orderLinkId":""},
        {"orderId":"","orderLinkId":""},{"orderId":"","orderLinkId":""}]},
        "retExtInfo":{"list":[{"code":0},{"code":0},{"code":0},{"code":0},{"code":0},
        {"code":110017,"msg":"zero"},{"code":110017,"msg":"zero"},{"code":110017,"msg":"zero"}]}}"#;
    let (result, ext) = success(body);
    let refused = || Row::Refused {
        code: 110017,
        message: "zero".into(),
    };
    let expected = Ok(vec![
        Row::Accepted("new".into()),
        refused(),
        refused(),
        refused(),
    ]);
    assert_eq!(created_rows(result, ext, &sent, &peers(&known)), expected);
    let links = [Some("c1"), Some("c2"), Some("c3"), Some("c4")];
    assert_eq!(
        created_rows(result, ext, &links, &peers(&known)),
        expected,
        "our own client IDs came back empty"
    );
    assert_eq!(
        created_rows(result, ext, &sent, &peers(&known[..3])),
        Err(Malformed),
        "a resized order we did not know of could be any of the rows"
    );
    assert_eq!(
        created_rows(result, ext, &[None; 5], &peers(&known)),
        Err(Malformed),
        "fewer rows than orders sent"
    );
    let named = body.replacen(
        r#""new","orderLinkId":"""#,
        r#""new","orderLinkId":"other""#,
        1,
    );
    let (result, ext) = success(&named);
    assert_eq!(
        created_rows(result, ext, &sent, &peers(&known)),
        Err(Malformed),
        "a client ID we never sent"
    );
}

#[test]
fn created_rows_match_by_count_echo_and_unique_ids() {
    let body = r#"{"retCode":0,"result":{"list":[
        {"orderId":"n1","orderLinkId":"c1"},{"orderId":"","orderLinkId":""}]},
        "retExtInfo":{"list":[{"code":0,"msg":"OK"},{"code":110007,"msg":"no balance"}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        created_rows(result, ext, &[Some("c1"), Some("c2")], &[]),
        Ok(vec![
            Row::Accepted("n1".into()),
            Row::Refused {
                code: 110007,
                message: "no balance".into()
            }
        ])
    );
    // Swapped echoes prove nothing about which request was accepted.
    assert_eq!(
        created_rows(result, ext, &[Some("c2"), Some("c1")], &[]),
        Err(Malformed)
    );
    // Wrong counts, missing statuses and positional rows are malformed.
    assert_eq!(
        created_rows(result, ext, &[Some("c1")], &[]),
        Err(Malformed)
    );
    assert_eq!(
        created_rows(result, None, &[Some("c1"), Some("c2")], &[]),
        Err(Malformed)
    );
    let (twice, twice_ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"n1"},{"orderId":"n1"}]},"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
    );
    assert_eq!(
        created_rows(twice, twice_ext, &[None, None], &[]),
        Err(Malformed)
    );
    // A refused row that names an order may have placed it.
    let (named, named_ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"n1"}]},"retExtInfo":{"list":[{"code":110007,"msg":"no balance"}]}}"#,
    );
    assert_eq!(created_rows(named, named_ext, &[None], &[]), Err(Malformed));
    for body in [
        r#"{"retCode":0,"result":{"list":[["n1","c1"]]},"retExtInfo":{"list":[{"code":0}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"n1","orderLinkId":"c1"}]},"retExtInfo":{"list":[[0,"OK"]]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"n1","orderLinkId":"c1"}]},"retExtInfo":{"list":[{"msg":"OK"}]}}"#,
        r#"{"retCode":0,"result":{"list":null},"retExtInfo":{"list":[{"code":0}]}}"#,
        r#"{"retCode":0,"result":{},"retExtInfo":{"list":[{"code":0}]}}"#,
    ] {
        let (result, ext) = success(body);
        assert_eq!(
            created_rows(result, ext, &[Some("c1")], &[]),
            Err(Malformed),
            "{body}"
        );
    }
}

#[test]
fn create_batch_unrequested_server_echoes_do_not_contradict_accepted_children() {
    for (first, second) in [("", ""), ("server-first", "server-second")] {
        let body = format!(
            r#"{{"retCode":0,"result":{{"list":[{{"orderId":"first","orderLinkId":"{first}"}},{{"orderId":"second","orderLinkId":"{second}"}}]}},"retExtInfo":{{"list":[{{"code":0,"msg":"OK"}},{{"code":0,"msg":"OK"}}]}}}}"#
        );
        let (result, ext) = success(&body);
        assert_eq!(
            created_rows(result, ext, &[None, None], &[]),
            Ok(vec![
                Row::Accepted("first".into()),
                Row::Accepted("second".into())
            ])
        );
    }
}

fn assert_create_echo_conflict(first: &str, second: &str, links: &[Option<&str>]) {
    let body = serde_json::json!({"retCode":0,"result":{"list":[
        {"orderId":"first","orderLinkId":first},{"orderId":"second","orderLinkId":second}
    ]},"retExtInfo":{"list":[{"code":0},{"code":0}]}})
    .to_string();
    let (result, ext) = success(&body);
    assert_eq!(created_rows(result, ext, links, &[]), Err(Malformed));
    let diagnostic = create_diagnostic(result, ext, links);
    assert!(diagnostic.contains(if links.contains(&Some(first)) {
        "echo=requested-elsewhere"
    } else {
        "echo=duplicated"
    }));
    assert!(!diagnostic.contains(first));
}

#[test]
fn create_batch_refuses_a_requested_echo_duplicated_on_an_unrequested_slot() {
    assert_create_echo_conflict("caller-b", "caller-b", &[None, Some("caller-b")]);
}

#[test]
fn create_batch_refuses_a_requested_echo_displaced_onto_an_unrequested_slot() {
    assert_create_echo_conflict("caller-b", "", &[None, Some("caller-b")]);
}

#[test]
fn create_batch_refuses_duplicated_unrequested_server_echoes() {
    assert_create_echo_conflict("same", "same", &[None, None]);
}

#[test]
fn create_batch_unsolicited_echo_cannot_duplicate_a_refused_rows_echo() {
    let (result, ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"first","orderLinkId":"server-link"},{"orderId":"","orderLinkId":"server-link"}]},"retExtInfo":{"list":[{"code":0},{"code":110007}]}}"#,
    );
    assert_eq!(
        created_rows(result, ext, &[None, None], &[]),
        Err(Malformed)
    );
}

#[test]
fn create_batch_keeps_distinct_unrequested_echoes_separate_from_requested_ids() {
    let (result, ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"first","orderLinkId":"server-first"},{"orderId":"second","orderLinkId":"caller-b"}]},"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
    );
    assert_eq!(
        created_rows(result, ext, &[None, Some("caller-b")], &[]),
        Ok(vec![
            Row::Accepted("first".into()),
            Row::Accepted("second".into())
        ])
    );
}

#[test]
fn create_batch_requested_echo_status_count_and_identity_guards_remain_strict() {
    for body in [
        r#"{"retCode":0,"result":{"list":[{"orderId":"first","orderLinkId":"wrong"},{"orderId":"second","orderLinkId":"caller-b"}]},"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"first"},{"orderId":"second"}]},"retExtInfo":{"list":[{"code":0}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"first"},{"orderId":"second"}]},"retExtInfo":{"list":[{"code":0},{"msg":"OK"}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"first"},{"orderId":"first"}]},"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"first"},{"orderId":"second"}]},"retExtInfo":{"list":[{"code":0},{"code":10001}]}}"#,
    ] {
        let (result, ext) = success(body);
        assert_eq!(
            created_rows(result, ext, &[Some("caller-a"), Some("caller-b")], &[]),
            Err(Malformed)
        );
    }
}

#[test]
fn batch_diagnostics_bound_child_details_and_never_include_identity_or_message_values() {
    let results: Vec<_> = (0..20)
        .map(|_| serde_json::json!({"orderId":"PRIVATE_NATIVE", "orderLinkId":"PRIVATE_LINK"}))
        .collect();
    let statuses: Vec<_> = (0..20)
        .map(|_| serde_json::json!({"code":10001,"msg":"PRIVATE_MESSAGE"}))
        .collect();
    let body =
        serde_json::json!({"retCode":0,"result":{"list":results},"retExtInfo":{"list":statuses}})
            .to_string();
    let (result, ext) = success(&body);
    let links = vec![Some("PRIVATE_REQUESTED"); 20];
    for diagnostic in [
        create_diagnostic(result, ext, &links),
        cancel_diagnostic(result, ext, &["PRIVATE_TARGET"]),
    ] {
        assert!(diagnostic.contains("omitted=12"), "{diagnostic}");
        assert!(diagnostic.contains("code=10001"), "{diagnostic}");
        assert!(diagnostic.contains("orderId=nonempty"), "{diagnostic}");
        assert!(diagnostic.len() < 2000, "{}", diagnostic.len());
        assert!(!diagnostic.contains("PRIVATE"), "{diagnostic}");
        assert_eq!(diagnostic.matches("status=valid").count(), 8);
    }
}

#[test]
fn batch_diagnostics_distinguish_missing_invalid_and_unrequested_fields() {
    let body = r#"{"retCode":0,"result":{"list":[{"orderId":null,"orderLinkId":7},{"orderId":"native","orderLinkId":"wrong"}]},"retExtInfo":{"list":[{"code":"bad"}]}}"#;
    let (result, ext) = success(body);
    let diagnostic = create_diagnostic(result, ext, &[None, Some("expected")]);
    for expected in [
        "orderId=null",
        "orderLinkId=invalid",
        "status=invalid,code=invalid",
        "echo=invalid",
        "status=missing,code=missing",
        "echo=mismatched",
    ] {
        assert!(diagnostic.contains(expected), "{expected}: {diagnostic}");
    }
    assert!(!diagnostic.contains("wrong"));
    assert!(!diagnostic.contains("expected"));
    let diagnostic = create_diagnostic(None, None, &[None]);
    assert!(diagnostic.contains("result.list=missing/0"));
    assert!(diagnostic.contains("orderId=missing-row"));
}

#[test]
fn cancelled_rows_need_one_status_per_order_and_the_requested_target() {
    let body = r#"{"retCode":0,"result":{"list":[{"orderId":"a"},{"orderId":"b"}]},
        "retExtInfo":{"list":[{"code":0,"msg":"OK"},{"code":110001,"msg":"order not exists"}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        cancelled(result, ext, &["a", "b"]),
        Ok(vec![
            Row::Accepted("a".into()),
            Row::Refused {
                code: 110001,
                message: "order not exists".into()
            }
        ])
    );
    // Native ID evidence, rather than original request position, binds each per-row status.
    assert_eq!(
        cancelled(result, ext, &["b", "a"]),
        Ok(vec![
            Row::Refused {
                code: 110001,
                message: "order not exists".into()
            },
            Row::Accepted("a".into()),
        ])
    );
    // A short status list never marks the unmatched order cancelled (#4).
    let (short, short_ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"a"},{"orderId":"b"}]},"retExtInfo":{"list":[{"code":0}]}}"#,
    );
    assert_eq!(cancelled(short, short_ext, &["a", "b"]), Err(Malformed));
    let (none, _) = success(r#"{"retCode":0,"result":{"list":[{"orderId":"a"}]}}"#);
    assert_eq!(cancelled(none, None, &["a"]), Err(Malformed));
}

#[test]
fn one_partial_stop_cancel_needs_exactly_one_status_and_no_other_target() {
    for (body, expected) in [
        (
            r#"{"retCode":0,"result":{"orderId":"p"},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
            Ok(Row::Accepted("p".into())),
        ),
        (
            r#"{"retCode":0,"retExtInfo":{"list":[{"code":110001,"msg":"gone"}]}}"#,
            Ok(Row::Refused {
                code: 110001,
                message: "gone".into(),
            }),
        ),
        (
            r#"{"retCode":0,"result":{"orderId":"other"},"retExtInfo":{"list":[{"code":0}]}}"#,
            Err(Malformed),
        ),
        (r#"{"retCode":0}"#, Err(Malformed)),
        (r#"{"retCode":0,"retExtInfo":{"list":[]}}"#, Err(Malformed)),
        (
            r#"{"retCode":0,"retExtInfo":{"list":[{}]}}"#,
            Err(Malformed),
        ),
        (
            r#"{"retCode":0,"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
            Err(Malformed),
        ),
    ] {
        let (result, ext) = success(body);
        assert_eq!(cancelled_one(result, ext, "p"), expected, "{body}");
    }
}

#[test]
fn cancel_all_needs_object_rows_and_a_successful_flag() {
    let (result, _) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"b"},{"orderId":"a"},{"orderId":"a"}],"success":"1"}}"#,
    );
    assert_eq!(cancelled_all(result), Ok(vec!["a".into(), "b".into()]));
    for body in [
        r#"{"retCode":0,"result":{"list":null,"success":"1"}}"#,
        r#"{"retCode":0,"result":{"list":[],"success":"0"}}"#,
        r#"{"retCode":0,"result":{"list":[["a"]]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":""}]}}"#,
        r#"{"retCode":0}"#,
    ] {
        let (result, _) = success(body);
        assert_eq!(cancelled_all(result), Err(Malformed), "{body}");
    }
}

#[test]
fn a_whole_refusal_carrying_rows_of_any_shape_contradicts_itself() {
    for body in [
        r#"{"retCode":10004,"result":[{"orderId":"x"}]}"#,
        r#"{"retCode":10004,"result":{"list":[{"orderId":"x"}]}}"#,
        r#"{"retCode":10004,"retExtInfo":{"list":[{"code":0}]}}"#,
        r#"{"retCode":10004,"retExtInfo":[{"code":0}]}"#,
    ] {
        let Ok(Answer::Refused { result, ext, .. }) = answer(body) else {
            panic!("{body}");
        };
        assert!(carries_rows(result, ext), "{body}");
    }
    let Ok(Answer::Refused { result, ext, .. }) =
        answer(r#"{"retCode":10004,"result":{},"retExtInfo":{}}"#)
    else {
        panic!()
    };
    assert!(!carries_rows(result, ext));
}

#[test]
fn evidence_keeps_only_wholly_well_formed_bounded_rows() {
    let (rows, _) = success(r#"{"retCode":0,"result":{"list":[{"orderId":"a"},{"orderId":"b"}]}}"#);
    assert_eq!(evidence_ids(rows), ["a", "b"]);
    let (single, _) = success(r#"{"retCode":0,"result":{"orderId":"a"}}"#);
    assert_eq!(evidence_ids(single), ["a"]);
    for body in [
        r#"{"retCode":0,"result":{"list":[{"orderId":"a"},123]}}"#,
        r#"{"retCode":0,"result":{"list":[["a"]]}}"#,
        r#"{"retCode":0,"result":{"list":[{"orderId":"a"},{}]}}"#,
    ] {
        let (result, _) = success(body);
        assert!(evidence_ids(result).is_empty(), "{body}");
    }
}

#[test]
fn margin_success_needs_no_reason_rows_of_any_shape() {
    for body in [
        r#"{"retCode":0}"#,
        r#"{"retCode":0,"result":{}}"#,
        r#"{"retCode":0,"result":{"reasons":[]}}"#,
    ] {
        assert_eq!(margin_applied(success(body).0), Ok(true), "{body}");
    }
    for body in [
        r#"{"retCode":0,"result":{"reasons":[{"reasonCode":"3400000","reasonMsg":""}]}}"#,
        r#"{"retCode":0,"result":{"reasons":[{}]}}"#,
    ] {
        assert_eq!(margin_applied(success(body).0), Ok(false), "{body}");
    }
    for body in [
        r#"{"retCode":0,"result":{"reasons":[[]]}}"#,
        r#"{"retCode":0,"result":{"reasons":null}}"#,
        r#"{"retCode":0,"result":{"reasons":{"reasonMsg":"x"}}}"#,
        r#"{"retCode":0,"result":{"reasons":[{"reasonCode":1}]}}"#,
    ] {
        assert_eq!(margin_applied(success(body).0), Err(Malformed), "{body}");
    }
}

#[test]
fn position_modes_need_object_rows_with_integer_indexes() {
    let (one_way, _) = success(
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0},{"symbol":"ETHUSDT","positionIdx":1}]}}"#,
    );
    assert_eq!(position_mode(one_way, "BTCUSDT"), Ok(false));
    assert_eq!(position_mode(one_way, "ETHUSDT"), Ok(true));
    assert!(position_mode(one_way, "SOLUSDT").is_err());
    let (conflict, _) = success(
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0},{"symbol":"BTCUSDT","positionIdx":1}]}}"#,
    );
    assert!(position_mode(conflict, "BTCUSDT").is_err());
    for body in [
        r#"{"retCode":0,"result":{"list":[["BTCUSDT",null,null,null,0]]}}"#,
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":"0"}]}}"#,
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":3}]}}"#,
        r#"{"retCode":0,"result":{}}"#,
        r#"{"retCode":0}"#,
    ] {
        let (result, _) = success(body);
        assert!(position_mode(result, "BTCUSDT").is_err(), "{body}");
    }
}

/// Decoder parity pins: what the serde-derived codec guaranteed implicitly.
#[test]
fn field_decoding_keeps_its_strictness() {
    // A duplicated known field is malformed; unknown fields are ignored.
    assert_eq!(
        answer(r#"{"retCode":0,"retCode":1}"#).err(),
        Some(Malformed)
    );
    assert!(answer(r#"{"retCode":0,"extra":[1,{"x":null}]}"#).is_ok());
    // A text field that is not a string (or null) is malformed; null is absent.
    assert_eq!(answer(r#"{"retCode":5,"retMsg":7}"#).err(), Some(Malformed));
    assert_eq!(
        refused(r#"{"retCode":5,"retMsg":null}"#),
        Some((5, String::new()))
    );
    let raw = |body: &'static str| Some(serde_json::from_str::<&RawValue>(body).unwrap());
    assert_eq!(created(raw(r#"{"orderId":7}"#), None), Err(Malformed));
    assert_eq!(created(raw(r#"{"orderId":null}"#), None), Err(Malformed));
    assert_eq!(
        created(raw(r#"{"orderId":"a","orderId":"b"}"#), None),
        Err(Malformed)
    );
    assert_eq!(
        created(raw(r#"{"orderId":"ab"}"#), None),
        Ok("ab".to_owned())
    );
    // Position rows need a string symbol and an exact integer index.
    let mode = |body: &'static str| position_mode(raw(body), "BTCUSDT");
    assert!(mode(r#"{"list":[{"symbol":"BTCUSDT","positionIdx":1.0}]}"#).is_err());
    assert!(mode(r#"{"list":[{"symbol":"BTCUSDT","positionIdx":"1"}]}"#).is_err());
    assert!(mode(r#"{"list":[{"symbol":7,"positionIdx":1}]}"#).is_err());
    assert_eq!(
        mode(r#"{"list":[{"symbol":"BTCUSDT","positionIdx":2}]}"#),
        Ok(true)
    );
    // A margin reason with a non-string code is malformed.
    assert_eq!(
        margin_applied(raw(r#"{"reasons":[{"reasonCode":1}]}"#)),
        Err(Malformed)
    );
}

#[test]
fn cancelled_rows_match_complete_echoes_by_native_id_instead_of_request_position() {
    let (result, ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"b"},{"orderId":"a"}]},"retExtInfo":{"list":[{"code":0},{"code":0}]}}"#,
    );
    assert_eq!(
        cancelled(result, ext, &["a", "b"]),
        Ok(vec![Row::Accepted("a".into()), Row::Accepted("b".into())])
    );
}

#[test]
fn cancelled_rows_keep_reordered_statuses_attached_to_their_echoed_order() {
    let (result, ext) = success(
        r#"{"retCode":0,"result":{"list":[{"orderId":"b"},{"orderId":"a"}]},"retExtInfo":{"list":[{"code":110020,"msg":"permission denied"},{"code":0}]}}"#,
    );
    assert_eq!(
        cancelled(result, ext, &["a", "b"]),
        Ok(vec![
            Row::Accepted("a".into()),
            Row::Refused {
                code: 110020,
                message: "permission denied".into()
            }
        ])
    );
}

#[test]
fn one_cancel_with_an_empty_echo_still_has_one_unambiguous_success_status() {
    for result in [
        r#"{"list":[{}]}"#,
        r#"{"list":[{"orderId":""}]}"#,
        r#"{"list":[]}"#,
    ] {
        let body =
            format!(r#"{{"retCode":0,"result":{result},"retExtInfo":{{"list":[{{"code":0}}]}}}}"#);
        let (result, ext) = success(&body);
        assert_eq!(
            cancelled(result, ext, &["a"]),
            Ok(vec![Row::Accepted("a".into())])
        );
    }
}

#[test]
fn cancelled_rows_refuse_foreign_duplicate_and_ambiguous_echoes() {
    for results in [
        r#"[{"orderId":"a"},{"orderId":"a"}]"#,
        r#"[{"orderId":"a"},{"orderId":"foreign"}]"#,
        r#"[{},{}]"#,
    ] {
        let body = format!(
            r#"{{"retCode":0,"result":{{"list":{results}}},"retExtInfo":{{"list":[{{"code":0}},{{"code":0}}]}}}}"#
        );
        let (result, ext) = success(&body);
        assert_eq!(cancelled(result, ext, &["a", "b"]), Err(Malformed));
    }
}

#[test]
fn cancel_shape_diagnostic_never_contains_response_values() {
    let body = r#"{"retCode":0,"retMsg":"private-ret-message","result":{"list":[{"orderId":"private-native-needle","orderLinkId":"private-client-needle"}]},"retExtInfo":{"list":[{"code":10005,"msg":"private-status-needle"}]}}"#;
    let (result, ext) = success(body);
    let diagnostic = cancel_diagnostic(result, ext, &["private-native-needle", "other"]);
    assert_eq!(
        diagnostic,
        "targets=2; result.list=array/1; retExtInfo.list=array/1; orderId fields/nonempty/matched=1/1/1; orderLinkId fields/nonempty=1/1; statuses success/failed/invalid=0/1/0; failure codes=10005; duplicated targets=0; foreign rows=0; children=[0:orderId=nonempty,orderLinkId=nonempty,status=valid,code=10005,echo=matched;1:orderId=missing-row,orderLinkId=missing-row,status=missing,code=missing,echo=absent]; omitted=0"
    );
    for value in [
        "private-ret-message",
        "private-native-needle",
        "private-client-needle",
        "private-status-needle",
    ] {
        assert!(!diagnostic.contains(value));
    }
}

#[test]
fn cancelled_rows_match_a_sole_unnamed_reordered_status_by_elimination() {
    for (code, expected) in [
        (0, Row::Accepted("a".into())),
        (
            110001,
            Row::Refused {
                code: 110001,
                message: String::new(),
            },
        ),
    ] {
        let body = format!(
            r#"{{"retCode":0,"result":{{"list":[{{}},{{"orderId":"b"}}]}},"retExtInfo":{{"list":[{{"code":{code}}},{{"code":0}}]}}}}"#
        );
        let (result, ext) = success(&body);
        assert_eq!(
            cancelled(result, ext, &["b", "a"]),
            Ok(vec![Row::Accepted("b".into()), expected])
        );
    }
}

fn over_count(results: &str, statuses: &str, targets: &[&str]) -> Result<Vec<Row>, Malformed> {
    let body = format!(
        r#"{{"retCode":0,"result":{{"list":{results}}},"retExtInfo":{{"list":{statuses}}}}}"#
    );
    let (result, ext) = success(&body);
    cancelled(result, ext, targets)
}

#[test]
fn an_over_count_whose_duplicate_echo_is_order_not_found_confirms_every_target() {
    assert_eq!(
        over_count(
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"c"},{"orderId":"b"},{"orderId":"d"}]"#,
            r#"[{"code":0},{"code":0},{"code":0},{"code":110001,"msg":"order not exists"},{"code":0}]"#,
            &["a", "b", "c", "d"],
        ),
        Ok(Vec::from(
            ["a", "b", "c", "d"].map(|id| Row::Accepted(id.into()))
        ))
    );
}

#[test]
fn an_over_count_keeps_a_target_with_only_a_failed_row_refused_beside_its_twin() {
    assert_eq!(
        over_count(
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"a"}]"#,
            r#"[{"code":0},{"code":110001,"msg":"order not exists"},{"code":0}]"#,
            &["a", "b"],
        ),
        Ok(vec![
            Row::Accepted("a".into()),
            Row::Refused {
                code: 110001,
                message: "order not exists".into()
            }
        ])
    );
}

#[test]
fn an_over_count_stays_malformed_unless_complete_named_and_order_not_found() {
    let targets = &["a", "b"];
    for (results, statuses) in [
        // A foreign ID carrying a failure code.
        (
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"foreign"}]"#,
            r#"[{"code":0},{"code":0},{"code":110001}]"#,
        ),
        // An unnamed extra row.
        (
            r#"[{"orderId":"a"},{"orderId":"b"},{}]"#,
            r#"[{"code":0},{"code":0},{"code":110001}]"#,
        ),
        // Unequal list lengths.
        (
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"b"}]"#,
            r#"[{"code":0},{"code":0}]"#,
        ),
        (
            r#"[{"orderId":"a"},{"orderId":"b"}]"#,
            r#"[{"code":0},{"code":0},{"code":110001}]"#,
        ),
        // A target missing from the echoes.
        (
            r#"[{"orderId":"a"},{"orderId":"a"},{"orderId":"a"}]"#,
            r#"[{"code":0},{"code":110001},{"code":110001}]"#,
        ),
        // A twin whose failure is not order-not-found.
        (
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"b"}]"#,
            r#"[{"code":0},{"code":0},{"code":110020,"msg":"permission denied"}]"#,
        ),
        // A twin with no success row.
        (
            r#"[{"orderId":"a"},{"orderId":"b"},{"orderId":"b"}]"#,
            r#"[{"code":0},{"code":110001},{"code":110001}]"#,
        ),
    ] {
        assert_eq!(
            over_count(results, statuses, targets),
            Err(Malformed),
            "{results} {statuses}"
        );
    }
}

#[test]
fn cancel_diagnostic_names_failure_codes_and_duplicated_targets() {
    let body = r#"{"retCode":0,"result":{"list":[{"orderId":"a"},{"orderId":"b"},{"orderId":"b"}]},
        "retExtInfo":{"list":[{"code":0},{"code":110020,"msg":"permission denied"},{"code":110001}]}}"#;
    let (result, ext) = success(body);
    assert_eq!(
        cancel_diagnostic(result, ext, &["a", "b"]),
        "targets=2; result.list=array/3; retExtInfo.list=array/3; orderId fields/nonempty/matched=3/3/3; orderLinkId fields/nonempty=0/0; statuses success/failed/invalid=1/2/0; failure codes=110020,110001; duplicated targets=1; foreign rows=0; children=[0:orderId=nonempty,orderLinkId=missing,status=valid,code=0,echo=matched;1:orderId=nonempty,orderLinkId=missing,status=valid,code=110020,echo=matched;2:orderId=nonempty,orderLinkId=missing,status=valid,code=110001,echo=matched]; omitted=0"
    );
}

#[test]
fn an_over_count_accepts_a_twin_whose_rows_are_all_successes() {
    // ddi2il ruling: repeated success rows agree; only a twin mixing in a failure needs 110001.
    assert_eq!(
        over_count(
            r#"[{"orderId":"b"},{"orderId":"a"},{"orderId":"b"}]"#,
            r#"[{"code":0},{"code":0},{"code":0}]"#,
            &["a", "b"],
        ),
        Ok(vec![Row::Accepted("a".into()), Row::Accepted("b".into())])
    );
}

fn over_count_with_foreign(
    results: &str,
    statuses: &str,
    targets: &[&str],
) -> Result<Cancelled, Malformed> {
    let body = format!(
        r#"{{"retCode":0,"result":{{"list":{results}}},"retExtInfo":{{"list":{statuses}}}}}"#
    );
    let (result, ext) = success(&body);
    cancelled_rows(result, ext, targets)
}

#[test]
fn a_foreign_success_beside_a_confirmed_target_is_counted_not_trusted() {
    // Prod e14185004edf: one target, plus a success echo for an order we never named.
    assert_eq!(
        over_count_with_foreign(
            r#"[{"orderId":"a","orderLinkId":""},{"orderId":"child","orderLinkId":""}]"#,
            r#"[{"code":0,"msg":"OK"},{"code":0,"msg":"OK"}]"#,
            &["a"],
        ),
        Ok(Cancelled {
            rows: vec![Row::Accepted("a".into())],
            foreign: vec!["child".into()],
        })
    );
    // Targets are judged from their own rows only, twins and refusals included.
    assert_eq!(
        over_count_with_foreign(
            r#"[{"orderId":"child"},{"orderId":"b"},{"orderId":"a"},{"orderId":"b"},{"orderId":"leg"}]"#,
            r#"[{"code":0},{"code":0},{"code":110020,"msg":"permission denied"},{"code":110001},{"code":0}]"#,
            &["a", "b"],
        ),
        Ok(Cancelled {
            rows: vec![
                Row::Refused {
                    code: 110020,
                    message: "permission denied".into()
                },
                Row::Accepted("b".into()),
            ],
            foreign: vec!["child".into(), "leg".into()],
        })
    );
}

#[test]
fn a_foreign_row_stays_malformed_when_it_failed_or_nothing_was_cancelled() {
    for (results, statuses) in [
        // A failure for an order we never named has no cascade to explain it.
        (
            r#"[{"orderId":"a"},{"orderId":"child"}]"#,
            r#"[{"code":0},{"code":110001}]"#,
        ),
        (
            r#"[{"orderId":"a"},{"orderId":"child"}]"#,
            r#"[{"code":0},{"code":110020}]"#,
        ),
        // A cascade needs a cancelled target to hang from.
        (
            r#"[{"orderId":"a"},{"orderId":"child"}]"#,
            r#"[{"code":110001},{"code":0}]"#,
        ),
        // Unnamed, unequal and missing-target shapes keep refusing.
        (r#"[{"orderId":"a"},{}]"#, r#"[{"code":0},{"code":0}]"#),
        (
            r#"[{"orderId":"a"},{"orderId":"child"}]"#,
            r#"[{"code":0},{"code":0},{"code":0}]"#,
        ),
        (
            r#"[{"orderId":"child"},{"orderId":"leg"}]"#,
            r#"[{"code":0},{"code":0}]"#,
        ),
    ] {
        assert_eq!(
            over_count_with_foreign(results, statuses, &["a"]),
            Err(Malformed),
            "{results} {statuses}"
        );
    }
}

#[test]
fn cancel_diagnostic_counts_foreign_rows_without_naming_them() {
    let body = r#"{"retCode":0,"result":{"list":[{"orderId":"target-needle","orderLinkId":""},{"orderId":"foreign-needle","orderLinkId":""}]},
        "retExtInfo":{"list":[{"code":0,"msg":"OK"},{"code":0,"msg":"OK"}]}}"#;
    let (result, ext) = success(body);
    let diagnostic = cancel_diagnostic(result, ext, &["target-needle"]);
    assert_eq!(
        diagnostic,
        "targets=1; result.list=array/2; retExtInfo.list=array/2; orderId fields/nonempty/matched=2/2/1; orderLinkId fields/nonempty=2/0; statuses success/failed/invalid=2/0/0; failure codes=; duplicated targets=0; foreign rows=1; children=[0:orderId=nonempty,orderLinkId=empty,status=valid,code=0,echo=matched;1:orderId=nonempty,orderLinkId=empty,status=valid,code=0,echo=foreign]; omitted=0"
    );
    assert!(!diagnostic.contains("needle"));
}
