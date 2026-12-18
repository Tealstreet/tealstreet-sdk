use super::*;

const ROWS: &[Row] = &[
    Row {
        key: Key::Int(-2011),
        verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
        only: Some(Intent::Cancel),
    },
    Row {
        key: Key::Int(-2011),
        verdict: Verdict::Refused(ErrorKind::Rejected),
        only: None,
    },
    Row {
        key: Key::Int(-1021),
        verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
        only: None,
    },
    Row {
        key: Key::Int(-1003),
        verdict: Verdict::Refused(ErrorKind::RateLimited),
        only: None,
    },
    Row {
        key: Key::Int(-1022),
        verdict: Verdict::Refused(ErrorKind::AuthInvalid),
        only: None,
    },
    Row {
        key: Key::Range(-1199, -1100),
        verdict: Verdict::Refused(ErrorKind::InvalidInput),
        only: None,
    },
    Row {
        key: Key::Text("EOrder:Insufficient funds"),
        verdict: Verdict::Refused(ErrorKind::Rejected),
        only: None,
    },
];

const PREFIX: CodeTable = CodeTable {
    rows: &[Row {
        key: Key::Message("Order was never placed, already canceled, or filled"),
        verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
        only: Some(Intent::Cancel),
    }],
    success: &[],
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    status: &[],
};

const TABLE: CodeTable = CodeTable {
    rows: ROWS,
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(None),
    status: &[(429, Verdict::Refused(ErrorKind::RateLimited))],
};

fn response(status: u16) -> Response<'static> {
    Response {
        status,
        headers: "",
        body: "",
    }
}

fn int(code: i64) -> Native<'static> {
    Native {
        code: NativeCode::Int(code),
        message: "native message",
    }
}

fn classify(status: u16, native: Option<&Native<'_>>, intent: Intent) -> Verdict {
    verdict(
        &TABLE,
        intent,
        Released::Response(&response(status)),
        native,
    )
}

#[test]
fn the_test_table_satisfies_its_own_invariants() {
    assert_table(&TABLE);
}

#[test]
fn transport_loss_after_release_is_unknown_network() {
    let (verdict, error) = write(&TABLE, Intent::Place, Released::Transport, None, "lost");
    assert_eq!(verdict, Verdict::Unknown(Some(ErrorKind::Network)));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.kind, Some(ErrorKind::Network));
}

#[test]
fn unproven_statuses_win_over_any_native_code() {
    for status in [408, 500, 502, 503, 504] {
        let verdict = classify(status, Some(&int(-1022)), Intent::Place);
        assert!(matches!(verdict, Verdict::Unknown(Some(_))), "{status}");
    }
    let resend = classify(503, Some(&int(-1021)), Intent::Place);
    assert!(!matches!(resend, Verdict::RefusedResend(_)));
    let (_, error) = write(
        &TABLE,
        Intent::Place,
        Released::Response(&response(500)),
        Some(&int(306)),
        "busy",
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.venue_code.as_deref(), Some("306"));
}

#[test]
fn a_decoded_native_code_overrides_the_status_kind() {
    // KuCoin 400002 (clock skew) arrives with HTTP 401.
    let verdict = classify(401, Some(&int(-1021)), Intent::Place);
    assert_eq!(verdict, Verdict::RefusedResend(ErrorKind::AuthInvalid));
    assert_eq!(
        classify(400, Some(&int(-1003)), Intent::Place),
        Verdict::Unknown(Some(ErrorKind::RateLimited))
    );
}

#[test]
fn a_bare_status_is_refusal_only_when_the_table_documents_it() {
    assert_eq!(
        classify(429, None, Intent::Place),
        Verdict::Unknown(Some(ErrorKind::RateLimited))
    );
    assert_eq!(
        classify(418, None, Intent::Place),
        Verdict::Unknown(Some(ErrorKind::RateLimited))
    );
    assert_eq!(
        classify(401, None, Intent::Place),
        Verdict::Unknown(Some(ErrorKind::AuthInvalid))
    );
    assert_eq!(classify(400, None, Intent::Place), Verdict::Unknown(None));
}

#[test]
fn a_success_status_without_a_native_error_is_a_malformed_ack() {
    assert_eq!(
        classify(200, None, Intent::Place),
        Verdict::Unknown(Some(ErrorKind::Internal))
    );
}

#[test]
fn intent_scoped_rows_win_and_satisfied_never_leaks_to_another_intent() {
    assert_eq!(
        classify(400, Some(&int(-2011)), Intent::Cancel),
        Verdict::Satisfied(SatisfiedIntent::Cancel)
    );
    assert_eq!(
        classify(400, Some(&int(-2011)), Intent::Place),
        Verdict::Refused(ErrorKind::Rejected)
    );
    let prefix = Native {
        code: NativeCode::None,
        message: "Order was never placed, already canceled, or filled",
    };
    let on = |status, native: &Native<'_>, intent| {
        verdict(
            &PREFIX,
            intent,
            Released::Response(&response(status)),
            Some(native),
        )
    };
    assert_eq!(
        on(200, &prefix, Intent::Cancel),
        Verdict::Satisfied(SatisfiedIntent::Cancel)
    );
    // No row for Amend: the code-less envelope is no evidence, so a 2xx stays malformed.
    assert_eq!(
        on(200, &prefix, Intent::Amend),
        Verdict::Unknown(Some(ErrorKind::Internal))
    );
    // Exact match only: an unstripped or foreign suffix is no success evidence.
    let suffixed = Native {
        code: NativeCode::None,
        message: "Order was never placed, already canceled, or filled; reason=other",
    };
    assert_eq!(
        on(200, &suffixed, Intent::Cancel),
        Verdict::Unknown(Some(ErrorKind::Internal))
    );
    assert_table(&PREFIX);
}

#[test]
fn success_codes_and_codeless_envelopes_never_become_refusals() {
    // A venue handing its success code to the classifier proves nothing.
    assert_eq!(
        classify(200, Some(&int(0)), Intent::Place),
        Verdict::Unknown(Some(ErrorKind::Internal))
    );
    // A code-less, unmatched envelope falls through to the status rules.
    let bare = Native {
        code: NativeCode::None,
        message: "<html>",
    };
    assert_eq!(
        classify(429, Some(&bare), Intent::Place),
        Verdict::Unknown(Some(ErrorKind::RateLimited))
    );
    assert_eq!(
        classify(400, Some(&bare), Intent::Place),
        Verdict::Unknown(None)
    );
}

#[test]
fn ranges_text_codes_and_unlisted_codes() {
    assert_eq!(
        classify(400, Some(&int(-1111)), Intent::Place),
        Verdict::Refused(ErrorKind::InvalidInput)
    );
    let text = Native {
        code: NativeCode::Text("EOrder:Insufficient funds"),
        message: "",
    };
    assert_eq!(
        classify(200, Some(&text), Intent::Place),
        Verdict::Refused(ErrorKind::Rejected)
    );
    assert_eq!(
        classify(400, Some(&int(-9999)), Intent::Place),
        Verdict::Unknown(None)
    );
}

#[test]
fn strict_integer_decoding_rejects_lookalikes() {
    assert_eq!(decode_int("-1022"), Some(-1022));
    assert_eq!(decode_int("\"40009\""), Some(40009));
    assert_eq!(decode_int("0"), Some(0));
    for token in [
        "40009.0",
        "4.0009e4",
        "+1",
        "01",
        "-0",
        "",
        "-",
        " 1",
        "1 ",
        "\"1",
        "1e3",
        "0x10",
        "99999999999999999999",
    ] {
        assert_eq!(decode_int(token), None, "{token:?}");
    }
}

#[test]
fn errors_keep_the_venue_message_and_native_evidence() {
    let (verdict, error) = write(
        &TABLE,
        Intent::Place,
        Released::Response(&Response {
            status: 400,
            headers: "Retry-After: 2\r\n",
            body: "",
        }),
        Some(&int(-1003)),
        "Too many requests",
    );
    assert_eq!(verdict, Verdict::Unknown(Some(ErrorKind::RateLimited)));
    assert_eq!(error.message, "Too many requests");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.venue_code.as_deref(), Some("-1003"));
    assert_eq!(error.venue_message.as_deref(), Some("native message"));
    assert_eq!(error.retry_after_ms, Some(2_000.0));
}

#[test]
fn reads_carry_kind_and_evidence_but_never_an_outcome() {
    let (_, error) = write(
        &TABLE,
        Intent::Read,
        Released::Response(&response(400)),
        Some(&int(-1022)),
        "bad key",
    );
    assert_eq!(error.kind, Some(ErrorKind::AuthInvalid));
    assert_eq!(error.outcome, None);
}

#[test]
fn retry_after_is_header_only_and_bounded() {
    let with = |headers: &'static str| Response {
        status: 200,
        headers,
        body: "",
    };
    assert_eq!(retry_after_ms(&with("")), None);
    assert_eq!(retry_after_ms(&with("Retry-After: 0\r\n")), None);
    assert_eq!(retry_after_ms(&with("Retry-After: soon\r\n")), None);
    assert_eq!(
        retry_after_ms(&with("Retry-After: 99999999\r\n")),
        Some(crate::startup::MAX_RATE_LIMIT_PAUSE_MS)
    );
}

#[test]
fn credential_evidence_comes_only_from_auth_refusal_rows() {
    assert_eq!(
        auth_outcome(&TABLE, &int(-1022)),
        Some(AuthOutcome::Rejected)
    );
    assert_eq!(auth_outcome(&TABLE, &int(-1003)), None);
    assert_eq!(auth_outcome(&TABLE, &int(-9999)), None);
}

#[test]
fn read_failures_carry_retry_evidence_and_never_an_outcome() {
    let at = |status, headers: &'static str, native: Option<&Native<'_>>| {
        read(
            &TABLE,
            Released::Response(&Response {
                status,
                headers,
                body: "",
            }),
            native,
            "read failed",
        )
    };
    let refused = at(400, "", Some(&int(-1022)));
    assert_eq!(refused.error.outcome, None);
    assert_eq!(refused.error.kind, Some(ErrorKind::AuthInvalid));
    assert_eq!(refused.retry, None);
    assert_eq!(
        at(400, "", Some(&int(-1021))).retry,
        Some(ReadRetry::NativeResend)
    );
    // 408 decides before the table: never a native resend.
    assert_eq!(
        at(408, "", Some(&int(-1021))).retry,
        Some(ReadRetry::ReadFailure)
    );
    assert_eq!(
        at(429, "Retry-After: 2\r\n", None).retry,
        Some(ReadRetry::After(2_000.))
    );
    assert_eq!(at(503, "", None).retry, Some(ReadRetry::ReadFailure));
    assert_eq!(
        at(503, "Retry-After: 5\r\n", None).retry,
        Some(ReadRetry::After(5_000.))
    );
    // A rate limit without a header still waits; an auth refusal never retries.
    assert_eq!(
        at(429, "", None).retry,
        Some(ReadRetry::After(DEFAULT_RATE_LIMIT_DEFERRAL_MS))
    );
    assert_eq!(
        at(400, "", Some(&int(-1003))).retry,
        Some(ReadRetry::After(DEFAULT_RATE_LIMIT_DEFERRAL_MS))
    );
    assert_eq!(
        at(418, "", None).retry,
        Some(ReadRetry::After(DEFAULT_RATE_LIMIT_DEFERRAL_MS))
    );
    assert_eq!(at(401, "", None).retry, None);
    let lost = read(&TABLE, Released::Transport, None, "lost");
    assert_eq!(lost.error.kind, Some(ErrorKind::Network));
    assert_eq!(lost.error.outcome, None);
    assert_eq!(lost.retry, Some(ReadRetry::ReadFailure));
}

#[test]
#[should_panic(expected = "overlap")]
fn assert_table_rejects_unpartitioned_overlaps() {
    const BAD: &[Row] = &[
        Row {
            key: Key::Range(-10, -1),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Int(-5),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
    ];
    assert_table(&CodeTable {
        rows: BAD,
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
#[should_panic(expected = "Satisfied needs")]
fn assert_table_rejects_satisfied_without_its_intent() {
    const BAD: &[Row] = &[Row {
        key: Key::Int(1),
        verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
        only: None,
    }];
    assert_table(&CodeTable {
        rows: BAD,
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
#[should_panic(expected = "only documented 4xx")]
fn assert_table_rejects_unproven_status_rows() {
    assert_table(&CodeTable {
        rows: &[],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[(503, Verdict::Refused(ErrorKind::VenueUnavailable))],
    });
}

fn project(items: &[BatchItem<'_>], expected: usize) -> crate::request_context::WriteResult {
    batch(
        &TABLE,
        Intent::Place,
        &response(200),
        expected,
        items,
        "batch failed",
    )
    .unwrap()
}

#[test]
fn batch_projection_owns_count_ids_and_the_fact_kind() {
    use crate::request_context::WriteResult;
    let refused = BatchItem::Native(int(-1111));
    let unknown = BatchItem::Native(int(-9999));
    assert_eq!(
        project(&[BatchItem::Accepted("a"), BatchItem::Accepted("b")], 2),
        WriteResult::Accepted {
            order_ids: vec!["a".into(), "b".into()]
        }
    );
    let WriteResult::KnownPartial(error) = project(&[BatchItem::Accepted("a"), refused], 2) else {
        panic!("accepted plus refused is a known partial");
    };
    let partial = error.partial.unwrap();
    assert_eq!(partial.order_ids, ["a"]);
    assert_eq!((partial.total, partial.failed_index), (Some(2), Some(1)));
    assert!(matches!(
        project(&[refused, refused], 2),
        WriteResult::Rejected(_)
    ));
    let WriteResult::PartialUnknown(error) =
        project(&[refused, BatchItem::Accepted("a"), unknown], 3)
    else {
        panic!("any unknown item makes the batch unknown");
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let partial = error.partial.unwrap();
    assert_eq!(partial.order_ids, ["a"]);
    assert_eq!(partial.failed_index, Some(0), "first non-accepted position");
    let five = batch(
        &TABLE,
        Intent::Place,
        &response(503),
        1,
        &[BatchItem::Accepted("a")],
        "x",
    );
    assert!(
        matches!(five, Ok(WriteResult::Failed(_))),
        "a 5xx batch acknowledgement proves nothing"
    );
}

#[test]
fn a_short_or_empty_id_batch_ack_is_unknown_and_keeps_evidence_ids() {
    use crate::request_context::WriteResult;
    // Bybit row #3/#4: a short list must never become success or cancellation.
    for items in [
        &[BatchItem::Accepted("a")][..],
        &[][..],
        &[BatchItem::Accepted("a"), BatchItem::Accepted("")][..],
    ] {
        let WriteResult::Failed(error) = project(items, 2) else {
            panic!("count mismatch must be unknown");
        };
        assert_eq!(error.outcome, Some(Outcome::Unknown));
    }
    assert!(batch(&TABLE, Intent::Place, &response(200), 0, &[], "x").is_err());
    assert!(batch(&TABLE, Intent::Read, &response(200), 1, &[], "x").is_err());
}

#[test]
fn satisfied_cancel_items_are_effects_without_ids() {
    use crate::request_context::WriteResult;
    let gone = BatchItem::Native(int(-2011));
    let cancel = |items: &[BatchItem<'_>]| {
        batch(
            &TABLE,
            Intent::Cancel,
            &response(200),
            items.len(),
            items,
            "x",
        )
        .unwrap()
    };
    assert_eq!(
        cancel(&[gone, BatchItem::Accepted("a")]),
        WriteResult::Accepted {
            order_ids: vec!["a".into()]
        }
    );
    assert!(matches!(
        cancel(&[gone, BatchItem::Native(int(-1111))]),
        WriteResult::KnownPartial(_)
    ));
}

#[test]
#[should_panic(expected = "Message rows are only for code-less venues")]
fn assert_table_rejects_message_rows_beside_codes() {
    const BAD: &[Row] = &[
        Row {
            key: Key::Int(1),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Message("x"),
            verdict: Verdict::Unknown(None),
            only: None,
        },
    ];
    assert_table(&CodeTable {
        rows: BAD,
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
#[should_panic(expected = "cannot be Satisfied or RefusedResend")]
fn assert_table_rejects_resend_without_a_native_code() {
    assert_table(&CodeTable {
        rows: &[],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[(429, Verdict::RefusedResend(ErrorKind::RateLimited))],
    });
}

#[test]
fn unknown_fact_with_proven_effects_preserves_partial_unknown_authority() {
    use crate::request_context::{CommandWrites, Error, WriteResult};
    let ids = vec!["proven-native".to_owned()];
    let fact = fact(
        &TABLE,
        Intent::Cancel,
        Released::Response(&response(200)),
        Some(&int(-9999)),
        "remainder unresolved",
    )
    .for_attempt(crate::RequestId(1))
    .with_order_ids(&ids);
    let supplied = WriteFact::Failed {
        fact,
        known_effects: true,
    };
    assert!(supplied.belongs_to(crate::RequestId(1)));
    assert!(!supplied.belongs_to(crate::RequestId(2)));
    assert!(!supplied.resendable());
    let result = supplied.into_result();
    assert!(
        matches!(result, WriteResult::PartialUnknown(_)),
        "proven effects must remain distinct from evidence-only IDs: {result:?}"
    );
    let mut journal = CommandWrites::new(4).unwrap();
    journal.register(crate::RequestId(1), 1).unwrap();
    journal.released(crate::RequestId(1)).unwrap();
    journal.result(crate::RequestId(1), result).unwrap();
    assert_eq!(journal.validate_effects(crate::RequestId(1)), Ok(()));
    assert_eq!(
        journal.retry(crate::RequestId(1), crate::RequestId(2)),
        Err(Error::RetryForbidden)
    );
    assert_eq!(journal.succeed(), Err(Error::State));
    let terminal = journal.fail(VenueError::new("fallback")).unwrap();
    assert_eq!(terminal.outcome, Some(Outcome::Unknown));
    assert_eq!(terminal.partial.unwrap().order_ids, ids);
}

#[test]
fn batch_proven_subset_plus_unknown_keeps_only_subset_effect_authority() {
    use crate::request_context::WriteResult;
    let unknown = BatchItem::Native(int(-9999));
    let result = project(&[BatchItem::Accepted("proven"), unknown], 2);
    let WriteResult::PartialUnknown(error) = result else {
        panic!("proven subset must remain attributable: {result:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let partial = error.partial.unwrap();
    assert_eq!(partial.order_ids, ["proven"]);
    assert_eq!((partial.total, partial.failed_index), (Some(2), Some(1)));
    let gone = BatchItem::Native(int(-2011));
    let result = batch(
        &TABLE,
        Intent::Cancel,
        &response(200),
        2,
        &[gone, unknown],
        "uncertain",
    )
    .unwrap();
    let WriteResult::PartialUnknown(error) = result else {
        panic!("Satisfied is a proven cancel effect even without IDs");
    };
    assert!(
        error.partial.is_none(),
        "the existing error helper omits empty ID metadata"
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

#[test]
fn wholly_unproven_batch_or_fact_never_borrows_subset_authority() {
    use crate::request_context::{CommandWrites, Error, WriteResult};
    let unknown = BatchItem::Native(int(-9999));
    let fact = fact(
        &TABLE,
        Intent::Place,
        Released::Response(&response(200)),
        Some(&int(-9999)),
        "unknown",
    )
    .for_attempt(crate::RequestId(1))
    .with_order_ids(&["evidence".into()]);
    let mut results = vec![
        WriteFact::Failed {
            fact,
            known_effects: false,
        }
        .into_result(),
        project(&[unknown], 1),
        project(&[BatchItem::Accepted("evidence")], 2),
        project(
            &[BatchItem::Accepted("evidence"), BatchItem::Accepted("")],
            2,
        ),
        batch(
            &TABLE,
            Intent::Place,
            &response(503),
            2,
            &[BatchItem::Accepted("evidence"), unknown],
            "unproven status",
        )
        .unwrap(),
    ];
    for result in results.drain(..) {
        assert!(
            matches!(result, WriteResult::Failed(_)),
            "unproven reply: {result:?}"
        );
        let mut journal = CommandWrites::new(4).unwrap();
        journal.register(crate::RequestId(1), 1).unwrap();
        journal.released(crate::RequestId(1)).unwrap();
        journal.result(crate::RequestId(1), result).unwrap();
        assert_eq!(
            journal.validate_effects(crate::RequestId(1)),
            Err(Error::State)
        );
        assert_eq!(
            journal.fail(VenueError::new("fallback")).unwrap().outcome,
            Some(Outcome::Unknown)
        );
    }
}

#[test]
fn a_cdn_refusal_is_a_block_not_a_bad_key() {
    // CloudFront refusing the egress address answers 403 before the venue
    // sees the request (Bybit), so the key is not the cause.
    let page = "<HTML><HEAD><TITLE>ERROR: The request could not be satisfied</TITLE></HEAD>\
        <BODY>Request blocked. Generated by cloudfront (CloudFront)</BODY></HTML>";
    for status in [401, 403] {
        let blocked = Response {
            status,
            headers: "",
            body: page,
        };
        assert_eq!(
            verdict(&TABLE, Intent::Place, Released::Response(&blocked), None),
            Verdict::Unknown(Some(ErrorKind::RateLimited)),
            "HTTP {status}"
        );
        let failure = read(&TABLE, Released::Response(&blocked), None, "blocked");
        assert_eq!(failure.error.kind, Some(ErrorKind::RateLimited));
        assert!(
            matches!(failure.retry, Some(ReadRetry::After(_))),
            "a block waits like a rate limit"
        );
    }
    // A venue auth error that merely names a CloudFront host is still the key.
    let echoed = Response {
        status: 403,
        headers: "",
        body: r#"{"error":"invalid api key","host":"d1234.cloudfront.net"}"#,
    };
    assert_eq!(
        verdict(&TABLE, Intent::Place, Released::Response(&echoed), None),
        Verdict::Unknown(Some(ErrorKind::AuthPermission))
    );
    // Controls: a bare 403 is still the key, and native evidence still wins.
    assert_eq!(
        classify(403, None, Intent::Place),
        Verdict::Unknown(Some(ErrorKind::AuthPermission))
    );
    let coded = Response {
        status: 403,
        headers: "",
        body: page,
    };
    assert_eq!(
        verdict(
            &TABLE,
            Intent::Place,
            Released::Response(&coded),
            Some(&int(-1022))
        ),
        Verdict::Refused(ErrorKind::AuthInvalid)
    );
}

const REUSED: CodeTable = CodeTable {
    rows: &[
        // The plain row first, so only the scope rule (not table order) can pick the message row.
        Row {
            key: Key::Int(-2010),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::IntMessage(
                -2010,
                "Account has insufficient balance for requested action.",
            ),
            verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
            only: None,
        },
        Row {
            key: Key::IntMessage(-2020, "Unable to fill."),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
    ],
    success: &[],
    unlisted: Verdict::Unknown(None),
    status: &[],
};

#[test]
fn a_code_and_message_row_wins_over_the_plain_code_row_whatever_the_order() {
    assert_table(&REUSED);
    let native = |code, message| Native {
        code: NativeCode::Int(code),
        message,
    };
    let balance = native(
        -2010,
        "Account has insufficient balance for requested action.",
    );
    assert_eq!(
        REUSED.verdict(&balance, Intent::Place),
        Verdict::Refused(ErrorKind::InsufficientBalance)
    );
    // Another reason on the same code, or a reworded balance text, keeps the plain row.
    for other in [
        "Order would immediately match and take.",
        "Account has insufficient balance for requested action",
    ] {
        assert_eq!(
            REUSED.verdict(&native(-2010, other), Intent::Place),
            Verdict::Refused(ErrorKind::Rejected),
            "{other}"
        );
    }
    // With no plain row, a reworded text falls to `unlisted`, today's behaviour.
    assert_eq!(
        REUSED.verdict(&native(-2020, "Unable to fill"), Intent::Place),
        Verdict::Unknown(None)
    );
    // The message never matches a code-less or text-coded native.
    let codeless = Native {
        code: NativeCode::None,
        message: "Account has insufficient balance for requested action.",
    };
    assert_eq!(
        REUSED.verdict(&codeless, Intent::Place),
        Verdict::Unknown(None)
    );
}

#[test]
#[should_panic(expected = "cannot be Satisfied")]
fn a_code_and_message_row_cannot_claim_success() {
    assert_table(&CodeTable {
        rows: &[Row {
            key: Key::IntMessage(-2011, "Unknown order sent."),
            verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
            only: Some(Intent::Cancel),
        }],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
#[should_panic(expected = "overlap")]
fn a_duplicate_code_and_message_row_is_refused() {
    const ROW: Row = Row {
        key: Key::IntMessage(-2010, "x"),
        verdict: Verdict::Refused(ErrorKind::Rejected),
        only: None,
    };
    assert_table(&CodeTable {
        rows: &[ROW, ROW],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
#[should_panic(expected = "shadows this unscoped message row")]
fn an_unscoped_code_and_message_row_under_a_scoped_plain_row_is_refused() {
    assert_table(&CodeTable {
        rows: &[
            Row {
                key: Key::Int(-2010),
                verdict: Verdict::Refused(ErrorKind::Rejected),
                only: Some(Intent::Place),
            },
            Row {
                key: Key::IntMessage(
                    -2010,
                    "Account has insufficient balance for requested action.",
                ),
                verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
                only: None,
            },
        ],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

#[test]
fn a_code_and_message_row_in_the_plain_rows_scope_refines_it() {
    const SCOPED: CodeTable = CodeTable {
        rows: &[
            Row {
                key: Key::Int(-2010),
                verdict: Verdict::Refused(ErrorKind::Rejected),
                only: Some(Intent::Place),
            },
            Row {
                key: Key::IntMessage(
                    -2010,
                    "Account has insufficient balance for requested action.",
                ),
                verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
                only: Some(Intent::Place),
            },
        ],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    };
    assert_table(&SCOPED);
    let balance = Native {
        code: NativeCode::Int(-2010),
        message: "Account has insufficient balance for requested action.",
    };
    assert_eq!(
        SCOPED.verdict(&balance, Intent::Place),
        Verdict::Refused(ErrorKind::InsufficientBalance)
    );
}

#[test]
fn an_exact_code_before_its_range_refines_it() {
    const REFINED: CodeTable = CodeTable {
        rows: &[
            Row {
                key: Key::Int(51008),
                verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
                only: None,
            },
            Row {
                key: Key::Range(51000, 51999),
                verdict: Verdict::Refused(ErrorKind::Rejected),
                only: None,
            },
        ],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    };
    assert_table(&REFINED);
    let native = |code| Native {
        code: NativeCode::Int(code),
        message: "",
    };
    assert_eq!(
        REFINED.verdict(&native(51008), Intent::Place),
        Verdict::Refused(ErrorKind::InsufficientBalance)
    );
    assert_eq!(
        REFINED.verdict(&native(51009), Intent::Place),
        Verdict::Refused(ErrorKind::Rejected)
    );
}

#[test]
#[should_panic(expected = "overlap")]
fn an_exact_code_after_its_range_is_dead_and_refused() {
    assert_table(&CodeTable {
        rows: &[
            Row {
                key: Key::Range(51000, 51999),
                verdict: Verdict::Refused(ErrorKind::Rejected),
                only: None,
            },
            Row {
                key: Key::Int(51008),
                verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
                only: None,
            },
        ],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

const PHRASED: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Int(40999),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Phrase("Not enough position is available"),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
    ],
    success: &[],
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    status: &[],
};

#[test]
fn a_phrase_row_names_a_refusal_under_any_code_and_reports_the_venues_own() {
    assert_table(&PHRASED);
    for code in [NativeCode::Int(40999), NativeCode::Int(1), NativeCode::None] {
        for message in [
            "Not enough position is available",
            "not enough position is available.",
            "only 0.4 is free to close (Not enough position is available)",
        ] {
            let native = Native { code, message };
            assert_eq!(
                PHRASED.verdict(&native, Intent::Place),
                Verdict::Refused(ErrorKind::InvalidInput),
                "{code:?} {message}"
            );
            let error = fact(
                &PHRASED,
                Intent::Place,
                Released::Response(&response(400)),
                Some(&native),
                "x",
            );
            let own = match code {
                NativeCode::Int(code) => Some(code.to_string()),
                _ => None,
            };
            assert_eq!(error.error().venue_code, own);
        }
    }
    // An unproven or resend-granting code keeps its verdict: the text proves nothing more.
    for code in [40010, 50008, 40009] {
        let native = Native {
            code: NativeCode::Int(code),
            message: "Not enough position is available",
        };
        let plain = Native {
            code: NativeCode::Int(code),
            message: "",
        };
        assert_eq!(
            PHRASED_OVER_CODES.verdict(&native, Intent::Place),
            PHRASED_OVER_CODES.verdict(&plain, Intent::Place),
            "{code}"
        );
        assert!(
            !matches!(
                PHRASED_OVER_CODES.verdict(&native, Intent::Place),
                Verdict::Refused(_)
            ),
            "{code}"
        );
    }
    let other = Native {
        code: NativeCode::Int(40999),
        message: "Not enough balance",
    };
    assert_eq!(
        PHRASED.verdict(&other, Intent::Place),
        Verdict::Refused(ErrorKind::Rejected)
    );
}

#[test]
#[should_panic(expected = "no evidence")]
fn a_phrase_row_needs_real_text() {
    assert_table(&CodeTable {
        rows: &[Row {
            key: Key::Phrase(" ab "),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        }],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    });
}

const PHRASED_OVER_CODES: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Int(40009),
            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(40010),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Int(50008),
            verdict: Verdict::Unknown(Some(ErrorKind::Timeout)),
            only: None,
        },
        Row {
            key: Key::Phrase("Not enough position is available"),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
    ],
    success: &[],
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    status: &[],
};

#[test]
fn released_ambiguity_status_overrules_every_native_write_verdict() {
    for intent in [
        Intent::Place,
        Intent::Cancel,
        Intent::Amend,
        Intent::Setting,
    ] {
        for status in [408, 429, 500, 503] {
            for code in [-1021, -1022, -2011, -1003] {
                let fact = fact(
                    &TABLE,
                    intent,
                    Released::Response(&response(status)),
                    Some(&int(code)),
                    "native diagnostic",
                );
                assert!(
                    matches!(fact.verdict(), Verdict::Unknown(_)),
                    "{intent:?}/{status}/{code}: {fact:?}"
                );
                assert_eq!(fact.error().outcome, Some(Outcome::Unknown));
                assert_eq!(
                    fact.error().venue_code.as_deref(),
                    Some(code.to_string().as_str())
                );
                assert!(
                    !WriteFact::Failed {
                        fact,
                        known_effects: false
                    }
                    .resendable()
                );
            }
        }
    }
}

#[test]
fn released_ambiguity_native_rate_verdict_never_authorizes_a_write() {
    for intent in [
        Intent::Place,
        Intent::Cancel,
        Intent::Amend,
        Intent::Setting,
    ] {
        let response = Response {
            status: 200,
            headers: "Retry-After: 3\r\n",
            body: "",
        };
        let fact = fact(
            &TABLE,
            intent,
            Released::Response(&response),
            Some(&int(-1003)),
            "too many requests",
        );
        assert_eq!(
            fact.verdict(),
            Verdict::Unknown(Some(ErrorKind::RateLimited))
        );
        assert_eq!(fact.error().outcome, Some(Outcome::Unknown));
        assert_eq!(fact.error().retry_after_ms, Some(3000.));
        assert!(
            !WriteFact::Failed {
                fact,
                known_effects: false
            }
            .resendable()
        );
    }
}

#[test]
fn released_ambiguity_reads_keep_native_retry_and_rate_classification() {
    assert_eq!(
        classify(429, Some(&int(-1021)), Intent::Read),
        Verdict::RefusedResend(ErrorKind::AuthInvalid)
    );
    assert_eq!(
        classify(429, None, Intent::Read),
        Verdict::Refused(ErrorKind::RateLimited)
    );
    assert_eq!(
        classify(200, Some(&int(-1003)), Intent::Read),
        Verdict::Refused(ErrorKind::RateLimited)
    );
}

#[test]
fn released_ambiguity_batch_rate_row_keeps_accepted_prefix_unknown() {
    let response = response(200);
    let result = batch(
        &TABLE,
        Intent::Place,
        &response,
        2,
        &[BatchItem::Accepted("native"), BatchItem::Native(int(-1003))],
        "rate",
    )
    .unwrap();
    assert!(
        matches!(&result, crate::request_context::WriteResult::PartialUnknown(error) if error.outcome == Some(Outcome::Unknown))
    );
    let crate::request_context::WriteResult::PartialUnknown(error) = result else {
        panic!("unknown partial")
    };
    assert_eq!(error.partial.unwrap().order_ids, ["native"]);
}

#[test]
fn batch_code_less_rows_preserve_the_tables_unlisted_verdict() {
    use crate::request_context::WriteResult;
    let native = BatchItem::Native(Native {
        code: NativeCode::None,
        message: "Invalid TP/SL price.",
    });
    for unlisted in [
        Verdict::Refused(ErrorKind::Rejected),
        Verdict::Refused(ErrorKind::RateLimited),
        Verdict::Unknown(None),
    ] {
        let table = CodeTable {
            rows: &[],
            success: &[],
            status: &[],
            unlisted,
        };
        for status in [200, 408, 429, 500, 503] {
            let result = batch(
                &table,
                Intent::Place,
                &response(status),
                1,
                &[native],
                "known batch refusal",
            )
            .unwrap();
            if status == 200 && unlisted == Verdict::Refused(ErrorKind::Rejected) {
                let WriteResult::Rejected(error) = result else {
                    panic!("a proven code-less refusal stays Rejected: {result:?}");
                };
                assert_eq!(error.outcome, Some(Outcome::Rejected));
                assert_eq!(error.kind, Some(ErrorKind::Rejected));
            } else {
                let WriteResult::Failed(error) = result else {
                    panic!("ambiguous status or native rate stays Unknown: {result:?}");
                };
                assert_eq!(error.outcome, Some(Outcome::Unknown));
            }
        }
        let result = batch(
            &table,
            Intent::Place,
            &response(200),
            2,
            &[BatchItem::Accepted("accepted"), native],
            "partial batch refusal",
        )
        .unwrap();
        let error = if unlisted == Verdict::Refused(ErrorKind::Rejected) {
            let WriteResult::KnownPartial(error) = result else {
                panic!("proven partial refusal stays KnownPartial: {result:?}");
            };
            error
        } else {
            let WriteResult::PartialUnknown(error) = result else {
                panic!("native ambiguity keeps partial Unknown: {result:?}");
            };
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            error
        };
        assert_eq!(error.partial.unwrap().order_ids, ["accepted"]);
    }
}

#[test]
fn known_partial_evidence_is_reported_without_reclassifying_physical_failure() {
    use crate::request_context::WriteResult;
    use crate::write_plan::{Element, ElementResult, WritePlan};
    let mut plan = WritePlan::new(
        (0..3)
            .map(|index| Element {
                index,
                client_order_id: None,
                role: None,
            })
            .collect(),
    );
    let WriteResult::KnownPartial(error) = project(
        &[
            BatchItem::Accepted("accepted-native"),
            BatchItem::Native(int(-1111)),
        ],
        2,
    ) else {
        panic!("classifier must supply native KnownPartial evidence");
    };
    for index in 0..2 {
        plan.record(
            index,
            ElementResult::Unknown {
                error: Box::new(error.clone().outcome(Outcome::Unknown)),
            },
        )
        .unwrap();
    }
    let mut terminal = plan.attach(error.clone());
    let rows = terminal.elements.take().unwrap();
    assert_eq!(terminal, error);
    let partial = terminal.partial.unwrap();
    assert_eq!(partial.order_ids, ["accepted-native"]);
    assert_eq!((partial.total, partial.failed_index), (Some(2), Some(1)));
    assert!(
        rows[..2]
            .iter()
            .all(|row| matches!(row.result, ElementResult::Unknown { .. }))
    );
    assert_eq!(rows[2].result, ElementResult::NotSent { error: None });
}

const NATIVE_RATE_REFUSAL: CodeTable = CodeTable {
    rows: &[Row {
        key: Key::Int(6006),
        verdict: Verdict::RateLimitRefused,
        only: None,
    }],
    success: &[],
    unlisted: Verdict::Unknown(None),
    status: &[],
};

#[test]
fn exact_native_rate_rejection_is_known_but_never_resendable() {
    use crate::request_context::{CommandWrites, Error};
    assert_table(&NATIVE_RATE_REFUSAL);
    for intent in [
        Intent::Place,
        Intent::Cancel,
        Intent::Amend,
        Intent::Setting,
    ] {
        let response = Response {
            status: 200,
            headers: "Retry-After: 3",
            body: "",
        };
        let classified = fact(
            &NATIVE_RATE_REFUSAL,
            intent,
            Released::Response(&response),
            Some(&int(6006)),
            "native rate refusal",
        )
        .for_attempt(crate::RequestId(2));
        assert!(classified.verdict().is_refusal());
        assert_eq!(classified.error().outcome, Some(Outcome::Rejected));
        assert_eq!(classified.error().kind, Some(ErrorKind::RateLimited));
        assert_eq!(classified.error().retry_after_ms, Some(3000.));
        let write = WriteFact::Failed {
            fact: classified,
            known_effects: false,
        };
        assert!(!write.resendable());
        let mut journal = CommandWrites::new(4).unwrap();
        journal.register(crate::RequestId(2), 2).unwrap();
        journal.released(crate::RequestId(2)).unwrap();
        journal
            .result(crate::RequestId(2), write.into_result())
            .unwrap();
        assert_eq!(
            journal.retry(crate::RequestId(2), crate::RequestId(3)),
            Err(Error::RetryForbidden)
        );
        assert_eq!(
            journal.fail(VenueError::new("terminal")).unwrap().outcome,
            Some(Outcome::Rejected)
        );
    }
}

#[test]
fn exact_native_rate_rejection_does_not_override_unproven_status_or_transport() {
    for status in [408, 429, 500, 502, 503, 504] {
        let classified = fact(
            &NATIVE_RATE_REFUSAL,
            Intent::Place,
            Released::Response(&response(status)),
            Some(&int(6006)),
            "rate",
        );
        assert_eq!(
            classified.error().outcome,
            Some(Outcome::Unknown),
            "{status}"
        );
    }
    assert_eq!(
        fact(
            &NATIVE_RATE_REFUSAL,
            Intent::Place,
            Released::Transport,
            Some(&int(6006)),
            "lost"
        )
        .error()
        .outcome,
        Some(Outcome::Unknown)
    );
    let failure = read(
        &NATIVE_RATE_REFUSAL,
        Released::Response(&response(200)),
        Some(&int(6006)),
        "rate",
    );
    assert_eq!(failure.error.outcome, None);
    assert_eq!(
        failure.retry,
        Some(ReadRetry::After(DEFAULT_RATE_LIMIT_DEFERRAL_MS))
    );
}

#[test]
fn native_rate_rejection_requires_one_exact_code_not_a_default_range_message_or_status() {
    for key in [
        Key::Range(6000, 6010),
        Key::Message("native message"),
        Key::IntMessage(6006, "native message"),
    ] {
        let table = match key {
            Key::Range(..) => CodeTable {
                rows: &[Row {
                    key: Key::Range(6000, 6010),
                    verdict: Verdict::RateLimitRefused,
                    only: None,
                }],
                ..NATIVE_RATE_REFUSAL
            },
            Key::Message(_) => CodeTable {
                rows: &[Row {
                    key: Key::Message("native message"),
                    verdict: Verdict::RateLimitRefused,
                    only: None,
                }],
                ..NATIVE_RATE_REFUSAL
            },
            _ => CodeTable {
                rows: &[Row {
                    key: Key::IntMessage(6006, "native message"),
                    verdict: Verdict::RateLimitRefused,
                    only: None,
                }],
                ..NATIVE_RATE_REFUSAL
            },
        };
        for native in [
            int(6006),
            Native {
                code: NativeCode::None,
                message: "native message",
            },
        ] {
            assert!(matches!(
                verdict(
                    &table,
                    Intent::Place,
                    Released::Response(&response(200)),
                    Some(&native)
                ),
                Verdict::Unknown(_)
            ));
        }
        assert!(std::panic::catch_unwind(|| assert_table(&table)).is_err());
    }
    let table = CodeTable {
        rows: &[],
        unlisted: Verdict::RateLimitRefused,
        status: &[(400, Verdict::RateLimitRefused)],
        ..NATIVE_RATE_REFUSAL
    };
    for native in [None, Some(&int(6006))] {
        assert!(matches!(
            verdict(
                &table,
                Intent::Place,
                Released::Response(&response(400)),
                native
            ),
            Verdict::Unknown(_)
        ));
    }
    assert!(std::panic::catch_unwind(|| assert_table(&table)).is_err());
    let text_table = CodeTable {
        rows: &[Row {
            key: Key::Text("rateRefused"),
            verdict: Verdict::RateLimitRefused,
            only: None,
        }],
        ..NATIVE_RATE_REFUSAL
    };
    assert_table(&text_table);
    assert_eq!(
        text_table.verdict(
            &Native {
                code: NativeCode::Text("rateRefused"),
                message: ""
            },
            Intent::Place
        ),
        Verdict::RateLimitRefused
    );
}

#[test]
fn native_rate_rejection_cannot_be_granted_by_a_phrase() {
    let table = CodeTable {
        rows: &[Row {
            key: Key::Phrase("native message"),
            verdict: Verdict::RateLimitRefused,
            only: None,
        }],
        unlisted: Verdict::Refused(ErrorKind::Rejected),
        ..NATIVE_RATE_REFUSAL
    };
    assert!(std::panic::catch_unwind(|| assert_table(&table)).is_err());
    assert_eq!(
        table.verdict(&int(6006), Intent::Place),
        Verdict::Refused(ErrorKind::Rejected)
    );
}

/// TEALSTREET-NEXT-ENQ: ORDER_GONE marks only a proven refusal, never an uncertain one.
#[test]
fn order_gone_marks_only_a_proven_refusal() {
    let gone = Some(crate::error::ErrorCause::OrderGone);
    let refusal = || {
        fact(
            &TABLE,
            Intent::Amend,
            Released::Response(&response(400)),
            Some(&int(-2011)),
            "gone",
        )
    };
    assert!(refusal().verdict().is_refusal());
    assert_eq!(refusal().order_gone().error().cause_code, gone);
    assert_eq!(refusal().order_gone().unproven().error().cause_code, None);
    let uncertain = fact(
        &TABLE,
        Intent::Amend,
        Released::Response(&response(200)),
        Some(&int(-9999)),
        "unlisted",
    );
    assert!(matches!(uncertain.verdict(), Verdict::Unknown(_)));
    assert_eq!(uncertain.order_gone().error().cause_code, None);
}
/// TEALSTREET-NEXT-FC5: a refused nonce is an expected refusal under the same rule.
#[test]
fn nonce_refusal_is_an_expected_refusal_with_a_closed_wire_name() {
    let cause = crate::error::ErrorCause::NonceRefused;
    assert!(cause.expected_refusal());
    assert_eq!(
        cause.order_refusal_str(),
        None,
        "not an order.rejected reason"
    );
    assert_eq!(serde_json::to_value(cause).unwrap(), "NONCE_REFUSED");
}
#[test]
fn post_only_refusal_has_a_typed_cause_without_changing_legacy_text() {
    let error = crate::VenueError::post_only_refused("native refusal", "native refusal");
    assert_eq!(
        serde_json::to_value(error).unwrap()["causeCode"],
        "POST_ONLY_WOULD_TAKE"
    );
}
