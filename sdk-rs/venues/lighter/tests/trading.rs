// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Behavioral contracts use the documented native transaction fields.
mod support;
use safe_cex_engine::builder_fee::BuilderFee;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, TimerId};
use safe_cex_venue_lighter::Lighter;
use serde_json::{Value, json};
use support::*;

fn order(value: Value) -> PlaceOrderOpts {
    serde_json::from_value(value).unwrap()
}
fn limit() -> PlaceOrderOpts {
    order(json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90}))
}
fn ready_unattributed() -> (Engine<Lighter>, safe_cex_engine::SocketId) {
    let mut opts = options();
    opts.testnet = true;
    ready_with(opts)
}
fn place(e: &mut Engine<Lighter>, orders: Vec<PlaceOrderOpts>) {
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
}
fn http(e: &mut Engine<Lighter>, path: &str) -> HttpRequest {
    http_at(e, NOW, path)
}
fn http_at(e: &mut Engine<Lighter>, now: f64, path: &str) -> HttpRequest {
    let actions = safe_cex_engine::test_support::prepared_actions(e, now);
    let debug = format!("{actions:?}");
    actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains(path) => Some(r),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing request {path}: {debug}"))
}
fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
        } else {
            out.push(if b == b'+' { b' ' } else { b });
        }
    }
    String::from_utf8(out).unwrap()
}
fn param(r: &HttpRequest, key: &str) -> String {
    r.body
        .as_ref()
        .unwrap()
        .split('&')
        .find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then(|| decode(v))
        })
        .unwrap()
}
fn wire(r: &HttpRequest) -> Value {
    serde_json::from_str(&param(r, "tx_info")).unwrap()
}
fn begin(e: &mut Engine<Lighter>, orders: Vec<PlaceOrderOpts>) -> HttpRequest {
    place(e, orders);
    let nonce = http(e, "nextNonce");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    http(e, "sendTx")
}
fn ack(e: &mut Engine<Lighter>, r: &HttpRequest) {
    ack_at(e, NOW, r);
}
fn ack_at(e: &mut Engine<Lighter>, now: f64, r: &HttpRequest) {
    reply_at(
        e,
        now,
        r,
        200,
        r#"{"code":200,"tx_hash":"transaction-hash"}"#,
    );
    // An acknowledged placement completes only once the venue proves it.
    if creates(r) {
        prove_open(e, now);
    }
}
fn timer(e: &mut Engine<Lighter>) -> TimerId {
    safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms < NOW + 500.0 => Some(timer),
            _ => None,
        })
        .expect("submission pace")
}
fn failure(e: &mut Engine<Lighter>) -> String {
    safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => {
                if error.outcome == Some(Outcome::Unknown) {
                    assert!(error.message.contains("We couldn’t confirm this change") || safe_cex_engine::error::carries_guidance(&error.message, "The exchange reply didn’t confirm this change. Check your open orders before trying again."), "{error:?}");
                }
                Some(error.message)
            }
            _ => None,
        })
        .expect("command rejection")
}

#[test]
fn caller_id_on_later_batch_item_rejects_before_any_read_or_write() {
    let (mut e, _) = ready_unattributed();
    let mut bad = limit();
    bad.client_order_id = Some("caller".into());
    place(&mut e, vec![limit(), bad]);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
}

#[test]
fn native_stop_limit_edit_never_converts_to_a_market_stop() {
    for kind in [3, 5] {
        let (mut e, socket) = ready_unattributed();
        message(
            &mut e,
            socket,
            NOW + 1.0,
            &json!({
                "channel":"account_all_orders", "type":"update/account_all_orders", "orders":[{
                    "order_index":"42", "market_id":1, "status":"open", "type":kind,
                    "is_ask":true, "reduce_only":true, "initial_base_amount":"2",
                    "filled_base_amount":"0", "remaining_base_amount":"2",
                    "trigger_price":"80", "price":"79", "time_in_force":1
                }]
            })
            .to_string(),
        );
        assert_eq!(
            e.store()
                .order("42")
                .unwrap()
                .extra
                .as_ref()
                .unwrap()
                .conditional_order_price,
            Some(79.0)
        );
        e.handle(
            NOW + 1.0,
            Event::Command(Command::AmendOrder {
                command: 8,
                id: "42".into(),
                price: Some(81.0),
                amount: None,
            }),
        );
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1.0);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
        assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed {error, ..}) if error.outcome == Some(Outcome::NotSent))), "{out:?}");
        assert!(e.store().order("42").is_some());
    }
}

fn rejects_bybit_control_without_batch_effects(bad: PlaceOrderOpts) {
    let (mut e, _) = ready_unattributed();
    let before = e.snapshot_frame(NOW).to_vec();
    e.take_frame(NOW);
    place(&mut e, vec![limit(), bad]);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        actions.iter().all(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 7, error })
                if error.message.contains("Bybit BBO and TickSize controls")
        )),
        "unexpected batch effects: {actions:?}"
    );
    assert_eq!(actions.len(), 1, "batch must reject exactly once");
    assert_eq!(e.snapshot_frame(NOW), before);
    assert!(e.take_frame(NOW).is_none(), "rejection dirtied the store");
}

#[test]
fn bybit_bbo_on_later_batch_item_rejects_before_any_read_write_or_mutation() {
    let mut bad = limit();
    bad.bybit_bbo = Some(BybitBbo {
        side_type: "Queue".into(),
        level: 1.0,
    });
    rejects_bybit_control_without_batch_effects(bad);
}

#[test]
fn bybit_ticks_on_later_batch_item_reject_before_any_read_write_or_mutation() {
    for ticks in [0.0, 1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut bad = limit();
        bad.bybit_slippage_tolerance_ticks = Some(ticks);
        rejects_bybit_control_without_batch_effects(bad);
    }
}

#[test]
fn placement_scales_market_metadata_and_returns_native_index() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    let tx = wire(&r);
    assert_eq!(param(&r, "tx_type"), "14");
    assert_eq!(tx["BaseAmount"], 200);
    assert_eq!(tx["Price"], 9000);
    assert_eq!(tx["Nonce"], 10);
    assert_eq!(tx["TimeInForce"], 1);
    assert!(tx.get("L2TxAttributes").is_none());
    assert_eq!(tx["Sig"].as_str().unwrap().len(), 108);
    ack(&mut e, &r);
    let id = tx["ClientOrderIndex"].as_u64().unwrap().to_string();
    assert!(e.store().order(&id).is_some());
    assert!(e.store().order(&id).unwrap().client_order_id.is_none());
    assert!(safe_cex_engine::test_support::prepared_actions(&mut e, NOW).into_iter().any(|a|matches!(a,Action::Notice(Notice::CommandDone { result:ref ids,.. }) if ids==&format!("[\"{id}\"]"))));
}

#[test]
fn an_ecdsa_api_key_signs_placements_and_auth_tokens_with_64_byte_signatures() {
    let mut opts = options();
    opts.testnet = true;
    opts.secret = Some(format!("0x{}", "4c".repeat(32)));
    let (mut e, _) = ready_with(opts);
    let r = begin(&mut e, vec![limit()]);
    // base64 of r || s: 64 bytes is 88 characters (the Schnorr key's 80 bytes are 108).
    assert_eq!(wire(&r)["Sig"].as_str().unwrap().len(), 88);
    reply(
        &mut e,
        &r,
        200,
        r#"{"code":200,"tx_hash":"transaction-hash"}"#,
    );
    // The placement proof is an authenticated read.
    let proof = http(&mut e, "/api/v1/accountOrders?");
    let token = proof
        .url
        .split_once("auth=")
        .expect("proof read carries auth")
        .1;
    let signature = token.rsplit(':').next().unwrap();
    assert_eq!(signature.len(), 128, "ECDSA auth token is hex r || s");
}

#[test]
fn market_uses_side_bbo_before_mark_and_conditional_is_ioc_with_slippage_override() {
    let (mut e, _) = ready_unattributed();
    e.store_mut().update_ticker("ETH", |t| {
        t.ask = 110.0;
        t.mark = 100.0;
    });
    let r = begin(
        &mut e,
        vec![order(
            json!({"symbol":"ETH","type":"market","side":"buy","amount":0.001}),
        )],
    );
    assert_eq!(wire(&r)["Price"], 11220);
    assert_eq!(wire(&r)["TimeInForce"], 0);
    assert_eq!(wire(&r)["OrderExpiry"], 0);
    ack(&mut e, &r);
    safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .for_each(drop);
    place(
        &mut e,
        vec![order(
            json!({"symbol":"ETH","type":"stop_market","side":"sell","amount":0.2,"triggerPrice":95,"timeInForce":"PostOnly","maxSlippagePct":2}),
        )],
    );
    let r = http(&mut e, "sendTx");
    let tx = wire(&r);
    assert_eq!(tx["Type"], 2);
    assert_eq!(tx["Price"], 9310);
    assert_eq!(tx["TriggerPrice"], 9500);
    assert_eq!(tx["TimeInForce"], 0);
    assert!(tx["OrderExpiry"].as_u64().unwrap() > NOW as u64);
}

#[test]
fn plain_same_symbol_limits_use_batch_with_distinct_ids_and_sequential_nonces() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit(), limit()]);
    assert!(r.url.contains("sendTxBatch"));
    assert_eq!(param(&r, "tx_types"), "[14,14]");
    let infos: Vec<String> = serde_json::from_str(&param(&r, "tx_infos")).unwrap();
    let a: Value = serde_json::from_str(&infos[0]).unwrap();
    let b: Value = serde_json::from_str(&infos[1]).unwrap();
    assert_ne!(a["ClientOrderIndex"], b["ClientOrderIndex"]);
    assert_eq!(a["Nonce"], 10);
    assert_eq!(b["Nonce"], 11);
    reply(&mut e, &r, 200, r#"{"code":200,"tx_hash":["one"]}"#);
    assert!(failure(&mut e).contains(ENGINE_UNKNOWN_TEXT));
}

#[test]
fn generated_client_order_indices_are_receipted_before_the_signed_batch() {
    let (mut e, _) = ready_unattributed();
    place(&mut e, vec![limit(), limit()]);
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    let (progress_at, receipts) = actions
        .iter()
        .enumerate()
        .find_map(|(index, action)| match action {
            Action::Notice(Notice::CommandProgress {
                command: 7,
                receipts,
            }) => Some((index, receipts)),
            _ => None,
        })
        .expect("native client indices before submission");
    let (write_at, request) = actions
        .iter()
        .enumerate()
        .find_map(|(index, action)| match action {
            Action::Http(request) if request.url.contains("sendTxBatch") => Some((index, request)),
            _ => None,
        })
        .unwrap();
    assert!(progress_at < write_at);
    let infos: Vec<String> = serde_json::from_str(&param(request, "tx_infos")).unwrap();
    assert_eq!(receipts.len(), infos.len());
    for (receipt, info) in receipts.iter().zip(infos) {
        let wire: Value = serde_json::from_str(&info).unwrap();
        assert_eq!(receipt.symbol, "ETH");
        assert_eq!(receipt.kind, OrderIdentityKind::ClientOrderIndex);
        assert_eq!(
            receipt.identity,
            wire["ClientOrderIndex"].as_u64().unwrap().to_string()
        );
    }
    assert_ne!(receipts[0].identity, receipts[1].identity);
}

#[test]
fn bracket_waits_for_each_ack_and_gives_siblings_their_own_indexes() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2663-2683; base.ts:1456-1481.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:1885/serial-mixed-placement-and-market-children
    let (mut e, _) = ready_unattributed();
    let mut opts = limit();
    opts.kind = OrderType::Market;
    opts.price = None;
    opts.stop_loss = Some(95.0);
    opts.take_profit = Some(110.0);
    let first = begin(&mut e, vec![opts]);
    let entry = wire(&first);
    assert_eq!(entry["Type"], 1);
    ack(&mut e, &first);
    let t = timer(&mut e);
    e.handle(NOW + 100.0, Event::TimerFired { timer: t });
    let stop = http_at(&mut e, NOW + 100.0, "sendTx");
    let sl = wire(&stop);
    assert_eq!(sl["Type"], 2);
    assert_eq!(sl["IsAsk"], 1);
    assert_eq!(sl["ReduceOnly"], 1);
    assert_ne!(entry["ClientOrderIndex"], sl["ClientOrderIndex"]);
    ack_at(&mut e, NOW + 100.0, &stop);
    let t = timer(&mut e);
    e.handle(NOW + 200.0, Event::TimerFired { timer: t });
    let take = http_at(&mut e, NOW + 200.0, "sendTx");
    let tp = wire(&take);
    assert_eq!(tp["Type"], 4);
    assert_ne!(sl["ClientOrderIndex"], tp["ClientOrderIndex"]);
    ack_at(&mut e, NOW + 200.0, &take);
    assert!(safe_cex_engine::test_support::prepared_actions(&mut e, NOW).into_iter().any(|a|matches!(a,Action::Notice(Notice::CommandDone { result:ref ids,.. }) if serde_json::from_str::<Vec<String>>(ids).unwrap().len()==3)));
}

#[test]
fn lost_write_response_never_replays_and_next_command_refreshes_nonce() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.contains("sendTx")))
    );
    assert!(actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
        if error.outcome == Some(Outcome::Unknown))
    ));
    // The Unknown fences its symbol until the reconcile's orders read lands.
    for read in actions.iter().filter_map(|a| match a {
        Action::Http(r) if r.url.contains("accountActiveOrders") => Some(r.clone()),
        _ => None,
    }) {
        reply(&mut e, &read, 200, OPEN);
    }
    place(&mut e, vec![limit()]);
    assert!(http(&mut e, "nextNonce").url.contains("api_key_index=1"));
}

#[test]
fn known_invalid_nonce_rejection_allows_only_one_fresh_nonce_retry() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    reply(
        &mut e,
        &r,
        200,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    let t = timer(&mut e);
    e.handle(NOW + 150.0, Event::TimerFired { timer: t });
    let nonce = http_at(&mut e, NOW + 150.0, "nextNonce");
    reply_at(
        &mut e,
        NOW + 150.0,
        &nonce,
        200,
        r#"{"code":200,"nonce":20}"#,
    );
    let retry = http_at(&mut e, NOW + 150.0, "sendTx");
    assert_eq!(wire(&retry)["Nonce"], 20);
    assert_eq!(
        wire(&retry)["ClientOrderIndex"],
        wire(&r)["ClientOrderIndex"]
    );
    reply(
        &mut e,
        &retry,
        200,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    // TEALSTREET-NEXT-FC5: a typed, expected refusal that asks for a retry, not raw venue text.
    let error = failed_error(&mut e, NOW + 150.0).expect("command rejection");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::StaleNonce)
    );
    assert_eq!(error.venue_code.as_deref(), Some("21104"));
    assert!(error.message.ends_with("Try again."), "{error:?}");
    assert!(!error.message.contains("invalid nonce"), "{error:?}");
    assert!(
        !requests_at(&mut e, NOW + 1_000.0)
            .iter()
            .any(|r| r.url.contains("sendTx")),
        "never a third send"
    );
}

#[test]
fn a_limit_amend_is_one_native_modify_that_keeps_the_order() {
    // AGT-45: cancel-then-replace lost the resting order when the replacement
    // was refused. A plain limit now edits in place with ModifyOrder (tx 17).
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(92.0),
            amount: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let modify = http(&mut e, "sendTx");
    assert_eq!(param(&modify, "tx_type"), "17");
    let tx = wire(&modify);
    assert_eq!(
        (
            &tx["MarketIndex"],
            &tx["Index"],
            &tx["BaseAmount"],
            &tx["Price"],
            &tx["TriggerPrice"]
        ),
        (&json!(1), &json!(42), &json!(2000), &json!(9200), &json!(0))
    );
    reply(
        &mut e,
        &modify,
        200,
        r#"{"code":200,"tx_hash":"transaction-hash"}"#,
    );
    // AGT-77: the ACK no longer completes the amend; its executed tx does
    // (refusal and Unknown cases live in tests/amend_proof.rs).
    let tx = http(&mut e, "/api/v1/tx?by=hash&value=transaction-hash");
    reply(&mut e, &tx, 200, r#"{"code":200,"status":2}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx")))
    );
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { result, .. }) if result == r#"["42"]"#)), "{out:?}");
    assert!(e.store().order("42").is_some());
}

#[test]
fn a_refused_limit_modify_reports_the_venue_reason_and_keeps_the_order() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(92.0),
            amount: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let modify = http(&mut e, "sendTx");
    assert_eq!(param(&modify, "tx_type"), "17");
    reply(
        &mut e,
        &modify,
        200,
        r#"{"code":21702,"message":"not enough margin"}"#,
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx")))
    );
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
        if error.outcome == Some(Outcome::Rejected)
            && error.message.contains("Lighter order not changed")
            && error.message.contains("not enough margin"))
        ),
        "{out:?}"
    );
    assert!(e.store().order("42").is_some());
}

#[test]
fn a_limit_that_fills_before_its_modify_is_sent_is_not_modified() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(92.0),
            amount: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    e.store_mut().update_order("42", |o| {
        o.filled = 1.0;
        o.remaining = 1.0;
    });
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
        "{out:?}"
    );
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
        if error.outcome == Some(Outcome::NotSent) && error.message.contains("changed during amendment"))), "{out:?}");
}

// AGT-45: `a_limit_whose_replacement_is_refused_says_the_order_is_gone`,
// `successful_amend_uses_fresh_generated_index`, `fill_overtaking_cancel_ack_aborts_amendment`
// and `execution_after_cancel_ack_aborts_replacement_during_notification_suppression`
// pinned the plain-limit cancel-then-replace, which now sends one native modify
// (tests above). The fill-during-amendment guard remains for guarded replacements.

#[test]
fn a_stop_without_native_provenance_is_refused_before_cancel() {
    let (mut e, _) = ready_unattributed();
    e.store_mut().update_order("42", |o| {
        o.kind = OrderType::StopLoss;
        o.side = OrderSide::Sell;
        o.reduce_only = true;
    });
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(92.0),
            amount: None,
        }),
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed {error,..}) if error.outcome == Some(Outcome::NotSent) && error.message.contains("original unavailable"))));
    assert!(e.store().order("42").is_some());
}

#[test]
fn serialized_settings_compose_latest_accepted_leverage_and_margin_mode() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 8,
            symbol: "ETH".into(),
            leverage: 12.0,
            side: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    e.handle(
        NOW,
        Event::Command(Command::SetMarginType {
            command: 9,
            symbol: "ETH".into(),
            isolated: true,
        }),
    );
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let leverage = http(&mut e, "sendTx");
    assert_eq!(wire(&leverage)["InitialMarginFraction"], 1000);
    ack(&mut e, &leverage);
    let margin = http(&mut e, "sendTx");
    assert_eq!(wire(&margin)["InitialMarginFraction"], 1000);
    assert_eq!(wire(&margin)["MarginMode"], 1);
    ack(&mut e, &margin);
    assert_eq!(
        e.store().setting("ETH").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
}

#[test]
fn uncertain_settings_write_fences_queued_composition_until_fresh_snapshot() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 8,
            symbol: "ETH".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = http(&mut e, "sendTx");
    e.handle(
        NOW,
        Event::Command(Command::SetMarginType {
            command: 9,
            symbol: "ETH".into(),
            isolated: true,
        }),
    );
    e.handle(
        NOW,
        Event::HttpFailed {
            request: write.id,
            error: "lost",
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    let nonce = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("nextNonce") => Some(r),
            _ => None,
        })
        .unwrap();
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":20}"#);
    assert!(failure(&mut e).contains("settings update hasn’t been confirmed"));
}

#[test]
fn known_standard_tier_rejects_attribution_before_nonce_or_write() {
    let (mut e, _) = ready();
    place(&mut e, vec![limit()]);
    let tier = http(&mut e, "accountLimits");
    assert!(
        tier.headers
            .iter()
            .any(|(name, _)| name == &"authorization")
    );
    reply(
        &mut e,
        &tier,
        200,
        r#"{"code":200,"user_tier_name":"standard"}"#,
    );
    assert!(failure(&mut e).contains("Plus or Premium"));
}

#[test]
fn approval_requires_unexpired_matching_integrator_and_sufficient_fee_caps() {
    for (expiry, cap) in [(NOW as u64 - 1, 300), (NOW as u64 + 100_000, 249)] {
        let (mut e, _) = ready();
        place(&mut e, vec![limit()]);
        let tier = http(&mut e, "accountLimits");
        reply(
            &mut e,
            &tier,
            200,
            r#"{"code":200,"user_tier_name":"premium"}"#,
        );
        let approval = http(&mut e, "/account?");
        reply(
            &mut e,
            &approval,
            200,
            &format!(
                r#"{{"code":200,"accounts":[{{"approved_integrators":[{{"account_index":158385,"approval_expiry":{expiry},"max_perps_taker_fee":{cap},"max_perps_maker_fee":0}}]}}]}}"#
            ),
        );
        assert!(failure(&mut e).contains("Approve Builder Fee"));
    }
}

#[test]
fn approved_attribution_is_present_on_signed_order() {
    for taker in [false, true] {
        let (mut e, _) = ready();
        let input = if taker {
            order(json!({"symbol":"ETH","type":"market","side":"buy","amount":0.2}))
        } else {
            limit()
        };
        place(&mut e, vec![input]);
        let tier = http(&mut e, "accountLimits");
        reply(
            &mut e,
            &tier,
            200,
            r#"{"code":200,"user_tier_name":"plus"}"#,
        );
        let approval = http(&mut e, "/account?");
        reply(
            &mut e,
            &approval,
            200,
            &format!(
                r#"{{"code":200,"accounts":[{{"approved_integrators":[{{"account_index":"158385","approval_expiry":{},"max_perps_taker_fee":300,"max_perps_maker_fee":0}}]}}]}}"#,
                NOW as u64 + 100_000
            ),
        );
        let nonce = http(&mut e, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let r = http(&mut e, "sendTx");
        assert_eq!(
            wire(&r)["L2TxAttributes"],
            json!({"1":158385,"2":250,"3":0})
        );
    }
}

#[test]
fn account_snapshot_started_during_settings_write_cannot_undo_acknowledgement() {
    for (command, leverage, margin) in [
        (
            Command::SetLeverage {
                command: 8,
                symbol: "ETH".into(),
                leverage: 5.0,
                side: None,
            },
            5.0,
            MarginType::Cross,
        ),
        (
            Command::SetMarginType {
                command: 8,
                symbol: "ETH".into(),
                isolated: true,
            },
            10.0,
            MarginType::Isolated,
        ),
    ] {
        // The private socket's first open is the resync this race needs.
        let mut opts = options();
        opts.testnet = true;
        let (mut e, socket) = ready_unopened_meta(opts, META);
        e.handle(NOW, Event::Command(command));
        let nonce = http(&mut e, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let write = http(&mut e, "sendTx");
        e.handle(NOW + 1.0, Event::WsOpened { socket });
        let held = requests_at(&mut e, NOW + 1.0)
            .into_iter()
            .find(|r| r.url.contains("/account?"))
            .unwrap();
        ack_at(&mut e, NOW + 1.0, &write);
        assert_eq!(e.store().positions()[0].leverage, leverage);
        assert_eq!(e.store().positions()[0].margin_type, Some(margin));
        let snapshot = ACCOUNT.replace(r#""position":"2""#, r#""position":"3""#);
        reply_at(&mut e, NOW + 2.0, &held, 200, &snapshot);
        assert_eq!(e.store().setting("ETH").unwrap().leverage, leverage);
        assert_eq!(e.store().setting("ETH").unwrap().margin_type, Some(margin));
        let position = &e.store().positions()[0];
        assert_eq!(position.leverage, leverage);
        assert_eq!(position.margin_type, Some(margin));
        assert_eq!(position.contracts, 3.0);
    }
}

#[test]
fn an_omitted_flat_market_does_not_clear_uncertain_settings_barrier() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 8,
            symbol: "BTC".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = http(&mut e, "sendTx");
    e.handle(
        NOW,
        Event::HttpFailed {
            request: write.id,
            error: "lost response",
        },
    );
    let read = http(&mut e, "/account?");
    reply(&mut e, &read, 200, ACCOUNT);
    safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .for_each(drop);
    e.handle(
        NOW,
        Event::Command(Command::SetMarginType {
            command: 9,
            symbol: "BTC".into(),
            isolated: true,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":20}"#);
    assert!(failure(&mut e).contains("settings update hasn’t been confirmed"));
}

#[test]
fn signed_perp_market_indexes_above_legacy_sentinel_are_supported() {
    let (mut e, _) = ready_unattributed();
    let mut markets = e.store().markets().to_vec();
    markets.iter_mut().find(|m| m.symbol == "ETH").unwrap().id = "4096".into();
    e.store_mut().set_markets(markets);
    let request = begin(&mut e, vec![limit()]);
    assert_eq!(wire(&request)["MarketIndex"], 4096);
}

#[test]
fn closing_limit_edit_preserves_native_limit_type() {
    for (side, old_price, new_price) in [
        (OrderSide::Sell, 110.0, 95.0),
        (OrderSide::Buy, 90.0, 105.0),
        (OrderSide::Sell, 95.0, 110.0),
        (OrderSide::Buy, 105.0, 90.0),
        (OrderSide::Buy, 90.0, 100.0),
    ] {
        let (mut e, socket) = ready_unattributed();
        e.store_mut().update_order("42", |o| {
            o.side = side;
            o.price = old_price;
            o.reduce_only = true;
        });
        e.store_mut().update_positions(|p| {
            p.side = if side == OrderSide::Buy {
                PositionSide::Short
            } else {
                PositionSide::Long
            };
        });
        let source = json!({"order_index":"42","client_order_index":"123","market_id":1,"status":"open","type":0,"time_in_force":1,
            "is_ask":side==OrderSide::Sell,"reduce_only":true,"initial_base_amount":"2","filled_base_amount":"0","remaining_base_amount":"2",
            "price":old_price.to_string(),"trigger_price":"0","order_expiry":NOW as u64+1_000_000,"trigger_status":"na",
            "parent_order_index":0,"parent_order_id":"0","to_trigger_order_id_0":"0","to_trigger_order_id_1":"0","to_cancel_order_id_0":"0","order_flags":0});
        message(
            &mut e,
            socket,
            NOW,
            &json!({"channel":"account_all_orders","orders":[source.clone()]}).to_string(),
        );
        assert_eq!(e.store().order("42").unwrap().kind, OrderType::Limit);
        e.handle(
            NOW,
            Event::Command(Command::AmendOrder {
                command: 8,
                id: "42".into(),
                price: Some(new_price),
                amount: None,
            }),
        );
        let nonce = http(&mut e, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let cancel = http(&mut e, "sendTx");
        ack(&mut e, &cancel);
        let t = timer(&mut e);
        e.handle(NOW + 100.0, Event::TimerFired { timer: t });
        let proof = http_at(&mut e, NOW + 100.0, "accountOrders");
        let mut canceled = source;
        canceled["status"] = json!("canceled");
        reply_at(
            &mut e,
            NOW + 100.0,
            &proof,
            200,
            &json!({"code":200,"orders":[canceled]}).to_string(),
        );
        let replacement = http_at(&mut e, NOW + 100.0, "sendTx");
        let tx = wire(&replacement);
        assert_eq!(tx["Type"], 0, "{side:?}: {old_price} -> {new_price}");
        assert_eq!(tx["TriggerPrice"], 0);
    }
}

fn completion(e: &mut Engine<Lighter>) -> (String, Option<Outcome>) {
    safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => {
                if error.outcome == Some(Outcome::Unknown) {
                    assert!(error.message.contains("We couldn’t confirm this change") || safe_cex_engine::error::carries_guidance(&error.message, "The exchange reply didn’t confirm this change. Check your open orders before trying again."), "{error:?}");
                }
                Some((error.message, error.outcome))
            }
            _ => None,
        })
        .expect("command completion")
}

#[test]
fn only_uncertain_submissions_report_an_unknown_outcome() {
    for (status, body, unknown) in [
        (503, r#"{"code":503,"message":"service unavailable"}"#, true),
        (200, "not json", true),
        (200, r#"{"code":200,"tx_hash":[]}"#, true),
        (400, r#"{"message":"missing code"}"#, true),
        (400, r#"{"code":21132,"message":"margin mode"}"#, false),
        (400, r#"{"code":21600,"message":"invalid order"}"#, false),
    ] {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        reply(&mut e, &r, status, body);
        let (message, outcome) = completion(&mut e);
        assert_eq!(
            outcome == Some(Outcome::Unknown),
            unknown,
            "{status} {body}: {message}"
        );
    }
}

#[test]
fn unknown_telemetry_is_once_per_completion_and_absent_for_refusals() {
    check_unknown_telemetry(&[
        (503, r#"{"code":503,"message":"unavailable"}"#, 1),
        (400, r#"{"code":21600,"message":"invalid order"}"#, 0),
    ]);
}

#[test]
fn unknown_telemetry_is_once_for_venue_decoded_uncertainty() {
    check_unknown_telemetry(&[
        (200, "not json", 1),
        (200, r#"{"code":23000,"message":"quota"}"#, 1),
    ]);
}

fn check_unknown_telemetry(cases: &[(u16, &str, usize)]) {
    for &(status, body, expected) in cases {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        reply(&mut e, &r, status, body);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let events: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), expected, "{status} {body}");
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. })))
                .count(),
            1
        );
        // A nonempty Unknown journal reports through `trade_finish`'s journal
        // event; only an empty journal uses the request-correlated projection.
        if let Some(event) = events
            .first()
            .filter(|event| event.fields.iter().all(|(key, _)| *key != "journal"))
        {
            assert!(
                event
                    .fields
                    .contains(&("request", r.id.0.to_string().into()))
            );
            assert!(event.fields.contains(&("status", status.into())));
        }
        reply(&mut e, &r, status, body);
        reply(&mut e, &r, 200, r#"{"code":200,"tx_hash":"late"}"#);
        assert!(
            !safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
                .iter()
                .any(|a| matches!(a,
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"))
        );
    }
}

#[test]
fn unknown_telemetry_omits_status_for_released_transport_failure() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "synthetic transport loss",
        },
    );
    let events: Vec<_> = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1);
    assert!(
        events[0]
            .fields
            .contains(&("request", r.id.0.to_string().into()))
    );
    assert!(!events[0].fields.iter().any(|(key, _)| *key == "status"));
}

#[test]
fn trailing_stop_is_rejected_instead_of_placing_a_market_order() {
    let (mut e, _) = ready_unattributed();
    place(
        &mut e,
        vec![order(
            json!({"symbol":"ETH","type":"trailing_stop_market","side":"sell","amount":0.2,"price":95,"reduceOnly":true}),
        )],
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { command: 7, error })
            if error.message.contains("trailing")
    )));
}

#[test]
fn write_failures_are_classified_without_changing_their_text() {
    use safe_cex_engine::ErrorKind;
    let failures = |e: &mut Engine<Lighter>| {
        safe_cex_engine::test_support::prepared_actions(e, NOW)
            .into_iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // A numeric Lighter code on a sub-500 answer is an explicit refusal.
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    reply(
        &mut e,
        &r,
        200,
        r#"{"code":21120,"message":"invalid order"}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.message, "invalid order");
    assert_eq!(
        (error.kind, error.outcome, error.venue_code.as_deref()),
        (
            Some(ErrorKind::Rejected),
            Some(Outcome::Rejected),
            Some("21120")
        )
    );
    // The sequencer may still accept individual transactions of a refused batch.
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit(), limit()]);
    assert!(r.url.contains("sendTxBatch"));
    reply(
        &mut e,
        &r,
        200,
        r#"{"code":21120,"message":"invalid order"}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    // A server error does not prove anything.
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    reply(&mut e, &r, 503, r#"{"code":21500,"message":"busy"}"#);
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    // Preflight refusals were never sent.
    let (mut e, _) = ready_unattributed();
    let mut bad = limit();
    bad.client_order_id = Some("caller".into());
    place(&mut e, vec![bad]);
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

fn reduce_buy() -> PlaceOrderOpts {
    order(
        json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90,"reduceOnly":true}),
    )
}
#[test]
fn reduce_only_waits_for_slow_account_completion_instead_of_a_fixed_delay() {
    let (mut e, _) = ready_unattributed();
    place(&mut e, vec![reduce_buy()]);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    let account = out
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("/account?") => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    let timer = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > NOW && *at_ms <= NOW + 10000.0 => {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .unwrap();
    assert!(
        timer.1 > NOW + 2000.0,
        "position-read deadline must allow slow reads"
    );
    reply_at(
        &mut e,
        NOW + 3000.0,
        &account,
        200,
        &ACCOUNT.replace("\"sign\":1", "\"sign\":-1"),
    );
    let nonce = http_at(&mut e, NOW + 3000.0, "nextNonce");
    reply_at(
        &mut e,
        NOW + 3000.0,
        &nonce,
        200,
        r#"{"code":200,"nonce":10}"#,
    );
    let submit = http_at(&mut e, NOW + 3000.0, "sendTx");
    assert_eq!(wire(&submit)["ReduceOnly"], 1);
    ack_at(&mut e, NOW + 3000.0, &submit);
    assert!(
        safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
            .into_iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
    );
    e.handle(NOW + 11000.0, Event::TimerFired { timer: timer.0 });
    assert!(
        !safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
            .into_iter()
            .any(|a| matches!(
                a,
                Action::Http(_) | Action::Notice(Notice::CommandFailed { .. })
            ))
    );
}
#[test]
fn explicit_invalid_margin_rejection_refreshes_account_without_resubmitting() {
    let (mut e, _) = ready_unattributed();
    let submit = begin(&mut e, vec![limit()]);
    reply(
        &mut e,
        &submit,
        400,
        r#"{"code":21613,"message":"invalid margin mode"}"#,
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        out.iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.contains("/account?")))
    );
    assert!(!out.iter().any(
        |a| matches!(a,Action::Http(r) if r.url.contains("sendTx")||r.url.contains("nextNonce"))
    ));
    assert!(out.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:7,error}) if error.venue_code.as_deref()==Some("21613")&&error.outcome==Some(Outcome::Rejected))));
}
#[test]
fn released_http_throttles_are_unknown_and_never_replay() {
    use safe_cex_engine::ErrorKind;
    for status in [405, 429] {
        let (mut e, _) = ready_unattributed();
        let submit = begin(&mut e, vec![limit()]);
        reply(
            &mut e,
            &submit,
            status,
            r#"{"code":23000,"message":"native throttle"}"#,
        );
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
            .into_iter()
            .collect::<Vec<_>>();
        let errors: Vec<_> = out
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{out:?}");
        let error = errors[0];
        if status == 429 {
            assert_eq!(error.kind, Some(ErrorKind::RateLimited));
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert!(error.message.contains("The exchange reply didn’t confirm this change: native throttle (23000). Check your open orders before trying again."));
            assert_eq!(error.venue_code.as_deref(), Some("23000"));
        } else {
            assert_eq!(error.kind, Some(ErrorKind::Internal));
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert!(error.message.contains("We couldn’t confirm this change"));
            assert!(
                error
                    .venue_message
                    .as_deref()
                    .is_some_and(|text| text.contains("native throttle"))
            );
        }
        assert!(!out.iter().any(
            |a| matches!(a,Action::Http(r) if r.url.contains("sendTx")||r.url.contains("nextNonce"))
        ));
    }
}

fn position_wait(e: &mut Engine<Lighter>) -> (HttpRequest, TimerId) {
    place(e, vec![reduce_buy()]);
    let out = safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    let account = out
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("/account?") => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    let timer = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 10000.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    assert!(!out.iter().any(
        |a| matches!(a,Action::Http(r) if r.url.contains("nextNonce")||r.url.contains("sendTx"))
    ));
    (account, timer)
}
fn assert_position_read_refused(e: &mut Engine<Lighter>) {
    let out = safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    let failures=out.iter().filter(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:7,error}) if error.outcome==Some(Outcome::NotSent))).count();
    assert_eq!(failures, 1, "{out:?}");
    assert!(!out.iter().any(
        |a| matches!(a,Action::Http(r) if r.url.contains("nextNonce")||r.url.contains("sendTx"))
    ));
}
#[test]
fn incomplete_empty_rejected_and_failed_position_reads_never_authorize_placement() {
    for (status, body) in [
        (200, r#"{"code":200,"accounts":[]}"#),
        (
            200,
            r#"{"code":200,"accounts":[{"index":718895,"total_asset_value":"1000","available_balance":"900","positions":[]}] }"#,
        ),
        (503, r#"{"code":503,"message":"busy"}"#),
        (200, "not json"),
        (
            200,
            r#"{"code":200,"accounts":[{"index":999,"total_asset_value":"1000","available_balance":"900","positions":[]}] }"#,
        ),
    ] {
        let (mut e, _) = ready_unattributed();
        let (account, timer) = position_wait(&mut e);
        reply_at(&mut e, NOW + 500.0, &account, status, body);
        assert_position_read_refused(&mut e);
        e.handle(NOW + 11000.0, Event::TimerFired { timer });
        assert!(
            !safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
                .into_iter()
                .any(|a| matches!(
                    a,
                    Action::Http(_) | Action::Notice(Notice::CommandFailed { .. })
                ))
        );
    }
    let (mut e, _) = ready_unattributed();
    let (account, _) = position_wait(&mut e);
    e.handle(
        NOW + 500.0,
        Event::HttpFailed {
            request: account.id,
            error: "scripted failure",
        },
    );
    assert_position_read_refused(&mut e);
}
#[test]
fn settings_only_or_malformed_target_cannot_confirm_retained_exposure() {
    for body in [
        r#"{"code":200,"accounts":[{"index":718895,"total_asset_value":"1000","available_balance":"900","positions":[{"market_id":1,"margin_mode":0,"initial_margin_fraction":1000}]}]}"#,
        r#"{"code":200,"accounts":[{"index":718895,"total_asset_value":"1000","available_balance":"900","positions":[{"market_id":1,"position":"bad","sign":-1}]}]}"#,
    ] {
        let (mut e, socket) = ready_unattributed();
        let (account, _) = position_wait(&mut e);
        message(
            &mut e,
            socket,
            NOW + 100.0,
            r#"{"type":"update/account_all","channel":"account_all:718895","positions":{"1":{"market_id":1,"position":"2","sign":-1,"avg_entry_price":"100"}}}"#,
        );
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
            .into_iter()
            .collect::<Vec<_>>();
        assert!(!out.iter().any(
            |a| matches!(a,Action::Http(r) if r.url.contains("nextNonce")||r.url.contains("sendTx"))
        ));
        assert_eq!(e.store().positions()[0].side, PositionSide::Short);
        reply_at(&mut e, NOW + 500.0, &account, 200, body);
        assert_position_read_refused(&mut e);
        assert_eq!(e.store().positions()[0].side, PositionSide::Short);
    }
}
#[test]
fn timed_out_position_snapshot_cannot_release_a_queued_order() {
    let (mut e, _) = ready_unattributed();
    let (account, timer) = position_wait(&mut e);
    e.handle(
        NOW + 100.0,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![reduce_buy()],
        }),
    );
    assert!(
        !safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
            .into_iter()
            .any(|a| matches!(a, Action::Http(_)))
    );
    e.handle(NOW + 10000.0, Event::TimerFired { timer });
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    for command in [7, 8] {
        assert_eq!(out.iter().filter(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:id,error}) if *id==command&&error.outcome==Some(Outcome::NotSent))).count(),1,"{out:?}");
    }
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    reply_at(
        &mut e,
        NOW + 11000.0,
        &account,
        200,
        &ACCOUNT.replace("\"sign\":1", "\"sign\":-1"),
    );
    assert!(!safe_cex_engine::test_support::prepared_actions(&mut e, NOW).into_iter().any(
        |a| matches!(a,Action::Http(r) if r.url.contains("nextNonce")||r.url.contains("sendTx"))
    ));
}
#[test]
fn rate_limit_without_rejection_proof_keeps_unknown_outcome() {
    use safe_cex_engine::ErrorKind;
    for (status, body) in [
        (405, "not json"),
        (429, r#"{"code":23000}"#),
        (429, r#"{"code":200,"message":"native no hash"}"#),
        (405, r#"{"message":"native missing code"}"#),
    ] {
        let (mut e, _) = ready_unattributed();
        let submit = begin(&mut e, vec![limit()]);
        reply(&mut e, &submit, status, body);
        let [error] = typed_failures(&mut e).try_into().unwrap();
        assert_eq!(
            error.kind,
            Some(if status == 429 {
                ErrorKind::RateLimited
            } else {
                ErrorKind::Internal
            })
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
    }
    let (mut e, _) = ready_unattributed();
    let submit = begin(&mut e, vec![limit(), limit()]);
    reply(
        &mut e,
        &submit,
        405,
        r#"{"code":23000,"message":"native throttle"}"#,
    );
    let [error] = typed_failures(&mut e).try_into().unwrap();
    assert_eq!(error.kind, Some(ErrorKind::Internal));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

fn typed_failures(e: &mut Engine<Lighter>) -> Vec<safe_cex_engine::VenueError> {
    safe_cex_engine::test_support::prepared_actions(e, NOW)
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .collect()
}

#[test]
fn position_read_failure_after_an_accepted_leg_does_not_claim_whole_command_not_sent() {
    let (mut e, _) = ready_unattributed();
    let submit = begin(&mut e, vec![limit(), reduce_buy()]);
    ack(&mut e, &submit);
    let account = http(&mut e, "/account?");
    e.handle(
        NOW + 200.0,
        Event::HttpFailed {
            request: account.id,
            error: "scripted failure",
        },
    );
    let [error] = typed_failures(&mut e).try_into().unwrap();
    assert_ne!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.contains("previously placed order indexes"));
}
#[test]
fn rate_limits_do_not_enter_nonce_retry_and_failed_prerequisites_are_not_sent() {
    use safe_cex_engine::ErrorKind;
    let (mut e, _) = ready_unattributed();
    let submit = begin(&mut e, vec![limit()]);
    reply(
        &mut e,
        &submit,
        405,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        !out.iter()
            .any(|a| matches!(a,Action::SetTimer {at_ms,..} if *at_ms < NOW+500.0))
    );
    assert!(out.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed {error,..}) if error.kind==Some(ErrorKind::Rejected)&&error.outcome==Some(Outcome::Rejected))), "{out:?}");
    // A rate-limited 21104 is no stale-nonce refusal: it never says "try again" (FC5).
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
        if error.cause_code != Some(safe_cex_engine::ErrorCause::StaleNonce)
            && !error.message.contains("Try again"))
        ),
        "{out:?}"
    );
    for status in [405, 429] {
        let (mut e, _) = ready_unattributed();
        place(&mut e, vec![limit()]);
        let nonce = http(&mut e, "nextNonce");
        reply(
            &mut e,
            &nonce,
            status,
            r#"{"code":23000,"message":"native throttle"}"#,
        );
        let [error] = typed_failures(&mut e).try_into().unwrap();
        assert_eq!(error.kind, Some(ErrorKind::RateLimited));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(error.venue_message.as_deref(), Some("native throttle"));
    }
}

#[test]
fn bare_rate_code_fences_dependent_settings_until_reconciliation() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 8,
            symbol: "ETH".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = http(&mut e, "sendTx");
    e.handle(
        NOW,
        Event::Command(Command::SetMarginType {
            command: 9,
            symbol: "ETH".into(),
            isolated: true,
        }),
    );
    reply(&mut e, &write, 405, r#"{"code":23000}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(out.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:8,error}) if error.outcome==Some(Outcome::Unknown))));
    let nonce = out
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("nextNonce") => Some(r),
            _ => None,
        })
        .unwrap();
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":20}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .collect::<Vec<_>>();
    assert!(
        !out.iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.contains("sendTx")))
    );
    assert!(out.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:9,error}) if error.message.contains("settings update hasn’t been confirmed"))));
}

#[test]
fn robinhood_attribution_uses_47296_or_the_explicit_override_on_both_networks() {
    for testnet in [false, true] {
        for override_index in [None, Some(999)] {
            let expected = override_index.unwrap_or(47_296);
            let mut options = options();
            options.robinhood = true;
            options.testnet = testnet;
            options.integrator_account_index = override_index;
            let (mut engine, _) = ready_with(options);
            place(&mut engine, vec![limit()]);
            let tier = http(&mut engine, "accountLimits");
            reply(
                &mut engine,
                &tier,
                200,
                r#"{"code":200,"user_tier_name":"plus"}"#,
            );
            let approval = http(&mut engine, "/account?");
            reply(
                &mut engine,
                &approval,
                200,
                &format!(
                    r#"{{"code":200,"accounts":[{{"approved_integrators":[{{"account_index":{expected},"approval_expiry":{},"max_perps_taker_fee":300,"max_perps_maker_fee":0}}]}}]}}"#,
                    NOW as u64 + 100_000
                ),
            );
            let nonce = http(&mut engine, "nextNonce");
            reply(&mut engine, &nonce, 200, r#"{"code":200,"nonce":10}"#);
            let submission = http(&mut engine, "sendTx");
            assert_eq!(
                wire(&submission)["L2TxAttributes"],
                json!({"1":expected,"2":250,"3":0})
            );
        }
    }
}

#[test]
fn documented_codes_in_a_200_refuse_a_placement_and_leave_no_fence() {
    for code in [21120, 21301, 21508, 21601, 21702, 21739] {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        let body = format!(r#"{{"code":{code},"message":"native"}}"#);
        reply(&mut e, &r, 200, &body);
        let (_, outcome) = completion(&mut e);
        assert_eq!(outcome, Some(Outcome::Rejected), "{code}");
        place(&mut e, vec![limit()]);
        http(&mut e, "nextNonce");
    }
}

#[test]
fn unproven_codes_in_a_200_stay_unknown_and_clear_on_the_next_read() {
    // 21728 is documented, but a duplicate says the first send may be live.
    for code in [29500, 21728, 99999, 23000, 23100] {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        let body = format!(r#"{{"code":{code},"message":"native"}}"#);
        reply(&mut e, &r, 200, &body);
        let settled = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            settled.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { error, .. })
                if error.outcome == Some(Outcome::Unknown))),
            "{code}: {settled:?}"
        );
        let reads: Vec<_> = settled
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) if r.url.contains("accountActiveOrders") => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert!(!reads.is_empty(), "{code}: the read starts with the answer");
        place(&mut e, vec![limit()]);
        let fenced = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            fenced.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { error, .. })
                if error.message.contains("confirm"))),
            "{code}: {fenced:?}"
        );
        for read in &reads {
            reply(&mut e, read, 200, OPEN);
        }
        place(&mut e, vec![limit()]);
        http(&mut e, "nextNonce");
    }
}

#[test]
fn a_refused_batch_in_a_200_keeps_its_unknown_handling() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit(), limit()]);
    assert!(r.url.contains("sendTxBatch"));
    reply(
        &mut e,
        &r,
        200,
        r#"{"code":21301,"message":"not enough collateral"}"#,
    );
    let (_, outcome) = completion(&mut e);
    assert_eq!(outcome, Some(Outcome::Unknown));
}

#[test]
fn a_maker_only_key_refusal_says_what_the_key_allows() {
    // The user's sendTx text; the numeric code was not captured, so both shapes are covered.
    for body in [
        r#"{"code":21800,"message":"maker-only api key can only send 0ms delay transactions"}"#,
        r#"{"message":"maker-only api key can only send 0ms delay transactions"}"#,
    ] {
        let (mut e, _) = ready_unattributed();
        e.handle(
            NOW,
            Event::Command(Command::SetLeverage {
                command: 8,
                symbol: "ETH".into(),
                leverage: 5.0,
                side: None,
            }),
        );
        let nonce = http(&mut e, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let write = http(&mut e, "sendTx");
        reply(&mut e, &write, 400, body);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let error = out
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error),
                _ => None,
            })
            .expect("maker-only failure");
        let diagnostic = "This Lighter API key is maker-only, which allows only post-only orders and cancels; change leverage or place market and stop orders from a key that is not maker-only: maker-only api key can only send 0ms delay transactions";
        if error.outcome == Some(Outcome::Unknown) {
            // A leverage change is a setting, so its guidance names the setting (TEALSTREET-NEXT-ESS).
            assert!(
                safe_cex_engine::error::carries_guidance(
                    &error.message,
                    "We couldn’t confirm this change. Check the setting before trying again."
                ),
                "{body}"
            );
            assert_eq!(
                error.venue_message.as_deref(),
                Some("maker-only api key can only send 0ms delay transactions")
            );
        } else {
            assert_eq!(error.message, diagnostic, "{body}");
        }
    }
}

#[test]
fn parity_grouped_children_use_parent_fill_without_child_minimums() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2514-2562.
    let metadata = META.replace("\"min_quote_amount\":\"1\"", "\"min_quote_amount\":\"100\"");
    let mut opts = options();
    opts.testnet = true;
    let (mut e, _) = ready_with_meta(opts, &metadata);
    let request = begin(
        &mut e,
        vec![order(json!({
            "symbol":"ETH", "type":"limit", "side":"buy", "amount":1,
            "price":100, "stopLoss":90, "takeProfit":110
        }))],
    );
    assert_eq!(param(&request, "tx_type"), "28");
    let payload = wire(&request);
    assert_eq!(payload["Orders"][0]["BaseAmount"], 1000);
    for child in [&payload["Orders"][1], &payload["Orders"][2]] {
        assert_eq!(child["BaseAmount"], 0);
        assert_eq!(child["ReduceOnly"], 1);
        assert_eq!(child["TimeInForce"], 0);
    }
}

fn parity_engine_with_limits(min: f64, max: f64, min_quote: f64) -> Engine<Lighter> {
    parity_ready_with_limits(min, max, min_quote).0
}

fn parity_ready_with_limits(
    min: f64,
    max: f64,
    min_quote: f64,
) -> (Engine<Lighter>, safe_cex_engine::SocketId) {
    let mut metadata: Value = serde_json::from_str(META).unwrap();
    let row = &mut metadata["order_book_details"][0];
    row["supported_size_decimals"] = json!(0);
    row["min_base_amount"] = json!(min.to_string());
    row["min_quote_amount"] = json!(min_quote.to_string());
    let mut options = options();
    options.testnet = true;
    let (mut e, socket) = ready_with_meta(options, &metadata.to_string());
    let mut markets = e.store().markets().to_vec();
    markets
        .iter_mut()
        .find(|m| m.symbol == "ETH")
        .unwrap()
        .limits
        .amount
        .max = max;
    e.store_mut().set_markets(markets);
    (e, socket)
}

fn parity_order(kind: OrderType, amount: f64) -> PlaceOrderOpts {
    let mut opts = limit();
    opts.kind = kind;
    opts.amount = amount;
    opts.price = Some(100.);
    opts
}

fn parity_refuses(mut e: Engine<Lighter>, orders: Vec<PlaceOrderOpts>) {
    place(&mut e, orders);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(_)))
            .count(),
        0,
        "invalid whole plan released transport"
    );
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(Outcome::NotSent))), "missing NotSent refusal");
}

fn parity_serial_sizes(mut e: Engine<Lighter>, orders: Vec<PlaceOrderOpts>) -> Vec<u64> {
    let mut request = begin(&mut e, orders);
    let mut sizes = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let mut now = NOW;
    for _ in 0..12 {
        let tx = wire(&request);
        sizes.push(tx["BaseAmount"].as_u64().unwrap());
        assert!(
            ids.insert(tx["ClientOrderIndex"].as_u64().unwrap()),
            "duplicate lot identity"
        );
        ack_at(&mut e, now, &request);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, now);
        if actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
        {
            assert_eq!(sizes.len(), ids.len());
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx")))
            );
            return sizes;
        }
        let (timer, at) = actions
            .into_iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if at_ms <= NOW + 1000. => Some((timer, at_ms)),
                _ => None,
            })
            .expect("next prepared lot pacing");
        now = at;
        e.handle(now, Event::TimerFired { timer });
        request = http_at(&mut e, now, "sendTx");
    }
    panic!("prepared plan did not finish");
}

#[test]
fn parity_market_orders_keep_the_legacy_minimum_exemption() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2433-2442.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-market-minima
    for (min, quote) in [(3.0, 1.0), (1.0, 400.0)] {
        assert_eq!(
            parity_serial_sizes(
                parity_engine_with_limits(min, 5.0, quote),
                vec![parity_order(OrderType::Market, 2.0)]
            ),
            [2]
        );
    }
}

#[test]
fn parity_mixed_placements_keep_the_market_minimum_exemption() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2433-2442,2711-2716.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:1885/serial-mixed-placement-and-market-children
    assert_eq!(
        parity_serial_sizes(
            parity_engine_with_limits(3.0, 5.0, 1.0),
            vec![
                parity_order(OrderType::Limit, 3.0),
                parity_order(OrderType::Market, 2.0),
            ]
        ),
        [3, 2]
    );
}

#[test]
fn parity_limit_lots_keep_legacy_remainder_allocation_and_tail_merge() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2483-2507.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-allocation-and-tail
    // KNOWN-ISSUE: legacy TS over-allocates (sum 9 of requested 8); kept for exact TS parity per Sam's decision.
    let sizes = parity_serial_sizes(
        parity_engine_with_limits(1.0, 5.0, 1.0),
        vec![parity_order(OrderType::Limit, 8.0)],
    );
    assert_eq!(sizes, [3, 3, 3]);
    assert_eq!(sizes.iter().sum::<u64>(), 9);

    // KNOWN-ISSUE: legacy TS over-allocates (sum 18 of requested 17); kept for exact TS parity per Sam's decision.
    let sizes = parity_serial_sizes(
        parity_engine_with_limits(3.0, 5.0, 1.0),
        vec![parity_order(OrderType::Limit, 17.0)],
    );
    assert_eq!(sizes, [4, 4, 4, 6]);
    assert_eq!(sizes.iter().sum::<u64>(), 18);
}

#[test]
fn parity_all_non_market_lots_validate_minimums_before_the_first_request() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2491-2507.
    parity_refuses(
        parity_engine_with_limits(4.0, 5.0, 1.0),
        vec![parity_order(OrderType::Limit, 8.0)],
    );
}

#[test]
fn parity_same_symbol_limit_batch_validates_the_last_row_before_transport() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2752-2799.
    parity_refuses(
        parity_engine_with_limits(3.0, 5.0, 1.0),
        vec![
            parity_order(OrderType::Limit, 3.0),
            parity_order(OrderType::Limit, 2.0),
        ],
    );
}

fn after_failure_next(e: &mut Engine<Lighter>, request: &HttpRequest) -> HttpRequest {
    ack(e, request);
    let timer = timer(e);
    e.handle(NOW + 100., Event::TimerFired { timer });
    http_at(e, NOW + 100., "sendTx")
}

fn after_failure_stops(e: &mut Engine<Lighter>, request: &HttpRequest) {
    reply_at(
        e,
        NOW + 100.,
        request,
        400,
        r#"{"code":21101,"message":"fixture refusal"}"#,
    );
    let mut actions = safe_cex_engine::test_support::prepared_actions(e, NOW + 100.);
    let timers: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms <= NOW + 1000. => Some((*timer, *at_ms)),
            _ => None,
        })
        .collect();
    for (timer, at) in timers {
        e.handle(at, Event::TimerFired { timer });
        actions.extend(safe_cex_engine::test_support::prepared_actions(e, at));
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
        "{actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. }))),
        "{actions:?}"
    );
}

#[test]
fn after_failure_market_lot_refusal_stops_later_exempt_lots() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2627-2655.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-market-minima
    // TS lighter.exchange.ts:2433-2442,2627-2655 exempts minima but throws on a lot failure.
    let mut e = parity_engine_with_limits(4., 5., 1000.);
    let first = begin(&mut e, vec![parity_order(OrderType::Market, 8.)]);
    assert_eq!(wire(&first)["BaseAmount"], 3);
    let second = after_failure_next(&mut e, &first);
    assert_eq!(wire(&second)["BaseAmount"], 3);
    after_failure_stops(&mut e, &second);
}

#[test]
fn after_failure_allocation_refusal_stops_the_legacy_oversized_tail() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2627-2655.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-allocation-and-tail
    // TS lighter.exchange.ts:2483-2499,2627-2655: [4,4,4,6], abort before the tail.
    let mut e = parity_engine_with_limits(3., 5., 1.);
    let first = begin(&mut e, vec![parity_order(OrderType::Limit, 17.)]);
    assert_eq!(wire(&first)["BaseAmount"], 4);
    let second = after_failure_next(&mut e, &first);
    assert_eq!(wire(&second)["BaseAmount"], 4);
    after_failure_stops(&mut e, &second);
}

#[test]
fn after_failure_valid_non_market_lots_stop_after_a_venue_refusal() {
    // TS lighter.exchange.ts:2491-2507,2646-2655: valid preflight does not swallow a refusal.
    let mut e = parity_engine_with_limits(1., 5., 1.);
    let first = begin(&mut e, vec![parity_order(OrderType::Limit, 8.)]);
    let second = after_failure_next(&mut e, &first);
    after_failure_stops(&mut e, &second);
}

#[test]
fn after_failure_serial_entry_refusal_stops_the_next_entry() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2711-2716.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:1885/serial-mixed-placement-and-market-children
    // TS lighter.exchange.ts:2711-2716 awaits each order without catching failures.
    let mut e = parity_engine_with_limits(1., 5., 1.);
    let first = begin(
        &mut e,
        vec![
            parity_order(OrderType::Limit, 1.),
            parity_order(OrderType::Market, 1.),
        ],
    );
    after_failure_stops(&mut e, &first);
}

#[test]
fn after_failure_market_child_refusal_skips_its_sibling_and_next_entry() {
    // Legacy TS: packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts:2673-2683.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:1885/serial-mixed-placement-and-market-children
    // TS lighter.exchange.ts:2673-2683 throws from the sibling loop; 2711-2716 stops entries.
    let mut e = parity_engine_with_limits(1., 5., 1.);
    let mut parent = parity_order(OrderType::Market, 1.);
    parent.stop_loss = Some(90.);
    parent.take_profit = Some(110.);
    let first = begin(&mut e, vec![parent, parity_order(OrderType::Limit, 1.)]);
    let sl = after_failure_next(&mut e, &first);
    assert_eq!(wire(&sl)["Type"], 2);
    after_failure_stops(&mut e, &sl);
}

#[test]
fn after_failure_native_limit_batch_is_not_retried_after_refusal() {
    // TS lighter.exchange.ts:2805-2823: one native batch, then rethrow (no per-row retry).
    let mut e = parity_engine_with_limits(1., 5., 1.);
    let batch = begin(&mut e, vec![parity_order(OrderType::Limit, 1.); 2]);
    assert!(batch.url.contains("sendTxBatch"));
    let rows: Vec<String> = serde_json::from_str(&param(&batch, "tx_infos")).unwrap();
    assert_eq!(rows.len(), 2);
    after_failure_stops(&mut e, &batch);
}

#[test]
fn after_failure_group_refusal_stops_the_next_entry_without_fallback() {
    // TS lighter.exchange.ts:2605-2621 rethrows grouped refusal; 2711-2716 stops entries.
    let mut e = parity_engine_with_limits(1., 5., 1.);
    let mut parent = parity_order(OrderType::Limit, 1.);
    parent.stop_loss = Some(90.);
    parent.take_profit = Some(110.);
    let group = begin(&mut e, vec![parent, parity_order(OrderType::Market, 1.)]);
    assert_eq!(param(&group, "tx_type"), "28");
    after_failure_stops(&mut e, &group);
}

#[test]
fn pin_grouped_parent_minimum_trigger_and_split_refuse_before_any_io() {
    // Legacy TS: lighter.exchange.ts:2491-2507,2514-2525 validates before grouped submit.
    for (amount, trigger) in [(1., 90.), (3., 0.), (6., 90.)] {
        let mut parent = parity_order(OrderType::Limit, amount);
        parent.stop_loss = Some(trigger);
        parity_refuses(parity_engine_with_limits(3., 5., 1.), vec![parent]);
    }
}

fn unknown_exception_empty_hash(mut e: Engine<Lighter>, orders: Vec<PlaceOrderOpts>) {
    let first = begin(&mut e, orders);
    let accepted = wire(&first)["ClientOrderIndex"].to_string();
    let second = after_failure_next(&mut e, &first);
    let payload = wire(&second);
    let unknown_ids: Vec<String> = match payload["Orders"].as_array() {
        Some(rows) => rows
            .iter()
            .map(|row| row["ClientOrderIndex"].to_string())
            .collect(),
        None => vec![payload["ClientOrderIndex"].to_string()],
    };
    reply_at(
        &mut e,
        NOW + 100.,
        &second,
        200,
        r#"{"code":200,"tx_hash":""}"#,
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
        "{actions:?}"
    );
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        })
        .expect("Unknown terminal");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.legacy_text().contains(&accepted),
        "accepted prefix missing: {error:?}"
    );
    assert!(
        error.message.contains("We couldn’t confirm this change")
            || safe_cex_engine::error::carries_guidance(
                &error.message,
                "The exchange reply didn’t confirm this change. Check your open orders before trying again."
            ),
        "{error:?}"
    );
    assert_eq!(
        error.partial.as_ref().unwrap().order_ids.as_slice(),
        std::slice::from_ref(&accepted)
    );
    for identity in &unknown_ids {
        assert!(
            error.message.contains(identity),
            "unknown identity missing: {error:?}"
        );
    }
    let event = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .expect("Unknown journal telemetry");
    assert!(event.message.contains(ENGINE_UNKNOWN_TEXT));
    assert!(
        event
            .fields
            .iter()
            .any(|(key, value)| *key == "outcome" && value.as_str() == Some("unknown"))
    );
    assert!(
        event
            .fields
            .contains(&("placedOrderIds", accepted.clone().into())),
        "{event:?}"
    );
    assert!(!event.fields.iter().any(|(key, _)| *key == "journal"));
    assert_eq!(
        error.message,
        format!(
            "{ENGINE_UNKNOWN_TEXT}; unknown order indexes: {}; previously placed order indexes: {}",
            json!(unknown_ids),
            json!([accepted])
        )
    );
}

#[test]
fn unknown_exception_market_lots_stop_after_an_empty_hash() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-market-minima
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at lighter.exchange.ts:2627-2660; api-client.ts:620-623.
    unknown_exception_empty_hash(
        parity_engine_with_limits(4., 5., 1000.),
        vec![parity_order(OrderType::Market, 8.)],
    );
}

#[test]
fn unknown_exception_allocation_and_tail_stop_after_an_empty_hash() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:2109/max-qty-splitting-allocation-and-tail
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at lighter.exchange.ts:2627-2660; api-client.ts:620-623.
    unknown_exception_empty_hash(
        parity_engine_with_limits(3., 5., 1.),
        vec![parity_order(OrderType::Limit, 17.)],
    );
}

#[test]
fn unknown_exception_valid_non_market_lots_stop_after_an_empty_hash() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at lighter.exchange.ts:2627-2660; api-client.ts:620-623.
    unknown_exception_empty_hash(
        parity_engine_with_limits(1., 5., 1.),
        vec![parity_order(OrderType::Limit, 8.)],
    );
}

#[test]
fn unknown_exception_serial_placements_stop_after_an_empty_hash() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: lighter | trading.rs:1885/serial-mixed-placement-and-market-children
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at lighter.exchange.ts:2673-2683,2711-2716; api-client.ts:620-623.
    let mut bracket = parity_order(OrderType::Market, 1.);
    bracket.stop_loss = Some(90.);
    bracket.take_profit = Some(110.);
    unknown_exception_empty_hash(
        parity_engine_with_limits(1., 5., 1.),
        vec![bracket, parity_order(OrderType::Limit, 1.)],
    );
}

#[test]
fn unknown_exception_grouped_protection_stops_after_an_empty_hash() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at lighter.exchange.ts:2605-2608,2711-2716; api-client.ts:620-623.
    let mut bracket = parity_order(OrderType::Limit, 1.);
    bracket.stop_loss = Some(90.);
    bracket.take_profit = Some(110.);
    unknown_exception_empty_hash(
        parity_engine_with_limits(1., 5., 1.),
        vec![
            parity_order(OrderType::Limit, 1.),
            bracket,
            parity_order(OrderType::Market, 1.),
        ],
    );
}

#[test]
fn unknown_exception_prior_plain_prefix_stays_placed() {
    unknown_exception_empty_hash(
        parity_engine_with_limits(1., 5., 1.),
        vec![parity_order(OrderType::Market, 1.); 3],
    );
}

#[test]
fn unknown_exception_prior_unconfirmed_group_is_not_reported_placed() {
    unknown_exception_prior_group(0);
}

#[test]
fn unknown_exception_prior_group_keeps_only_observed_legs_placed() {
    for observed in [1, 3] {
        unknown_exception_prior_group(observed);
    }
}

fn unknown_exception_prior_group(observed: usize) {
    let (mut e, socket) = parity_ready_with_limits(1., 5., 1.);
    let mut bracket = parity_order(OrderType::Limit, 1.);
    bracket.stop_loss = Some(90.);
    bracket.take_profit = Some(110.);
    let first = begin(
        &mut e,
        vec![
            bracket,
            parity_order(OrderType::Market, 1.),
            parity_order(OrderType::Market, 1.),
        ],
    );
    assert_eq!(param(&first, "tx_type"), "28");
    let group_ids: Vec<String> = wire(&first)["Orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["ClientOrderIndex"].to_string())
        .collect();
    assert_eq!(group_ids.len(), 3);
    let second = after_failure_next(&mut e, &first);
    let mut unknown = group_ids[observed..].to_vec();
    unknown.push(wire(&second)["ClientOrderIndex"].to_string());
    if observed > 0 {
        let rows: Vec<_> = group_ids[..observed]
            .iter()
            .enumerate()
            .map(|(i, id)| {
                json!({"order_index":(900_001 + i).to_string(), "client_order_index":id,
                    "market_id":1, "status":"open", "initial_base_amount":"1", "price":"100"})
            })
            .collect();
        message(
            &mut e,
            socket,
            NOW + 100.,
            &json!({"channel":"account_all_orders:718895", "orders":{"1":rows}}).to_string(),
        );
    }
    reply_at(
        &mut e,
        NOW + 100.,
        &second,
        200,
        r#"{"code":200,"tx_hash":""}"#,
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx")))
    );
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        })
        .expect("terminal Unknown");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("We couldn’t confirm this change"));
    let placed = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                event.fields.iter().find_map(|(key, value)| {
                    (*key == "placedOrderIds").then(|| value.as_str()).flatten()
                })
            }
            _ => None,
        })
        .expect("Unknown telemetry");
    assert_eq!(placed, group_ids[..observed].join(","), "{error:?}");
    assert!(
        error
            .message
            .contains(&format!("unknown order indexes: {}", json!(unknown)))
    );
    if observed == 0 {
        assert!(!error.message.contains("previously placed"), "{error:?}");
    } else {
        assert!(error.message.contains(&format!(
            "previously placed order indexes: {}",
            json!(group_ids[..observed])
        )));
    }
}

fn exempt_options(robinhood: bool) -> Options {
    let mut opts = options();
    opts.robinhood = robinhood;
    opts.skip_builder_fee = true;
    opts
}

/// Off case: `approved_attribution_is_present_on_signed_order` (tier, approval, attributes).
#[test]
fn a_builder_fee_exempt_account_skips_the_tier_and_approval_reads_and_signs_without_attributes() {
    for (robinhood, taker) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut e, _) = ready_with(exempt_options(robinhood));
        let input = if taker {
            order(json!({"symbol":"ETH","type":"market","side":"buy","amount":0.2}))
        } else {
            limit()
        };
        place(&mut e, vec![input]);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let reads: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reads.len(), 1, "robinhood={robinhood}: {actions:?}");
        assert!(
            reads[0].url.contains("nextNonce"),
            "no tier or approval read: {actions:?}"
        );
        reply(&mut e, &reads[0], 200, r#"{"code":200,"nonce":10}"#);
        let r = http(&mut e, "sendTx");
        if taker {
            assert_eq!(wire(&r)["TimeInForce"], 0, "taker must stay IOC");
        }
        assert!(
            wire(&r).get("L2TxAttributes").is_none(),
            "robinhood={robinhood}"
        );
    }
}

fn fee_options(robinhood: bool, builder_fee: BuilderFee) -> Options {
    let mut opts = options();
    opts.robinhood = robinhood;
    opts.builder_fee = builder_fee;
    opts
}

/// Answers the fee gate of the order just placed with an approval of `cap` for takers.
fn approve_up_to(e: &mut Engine<Lighter>, robinhood: bool, cap: u32) {
    let tier = http(e, "accountLimits");
    reply(e, &tier, 200, r#"{"code":200,"user_tier_name":"plus"}"#);
    let approval = http(e, "/account?");
    let account = if robinhood { 47296 } else { 158385 };
    let row = json!({"account_index":account,"approval_expiry":NOW as u64 + 100_000,
        "max_perps_taker_fee":cap,"max_perps_maker_fee":0});
    reply(
        e,
        &approval,
        200,
        &json!({"code":200,"accounts":[{"approved_integrators":[row]}]}).to_string(),
    );
}

fn signed_fees(e: &mut Engine<Lighter>) -> Value {
    let nonce = http(e, "nextNonce");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    wire(&http(e, "sendTx"))["L2TxAttributes"].clone()
}

/// The approval read compares with the trader's own rate, not the standard one.
#[test]
fn a_traders_own_rate_is_signed_for_takers_and_needs_only_its_own_approval() {
    for robinhood in [false, true] {
        for rate in [25, 100, 500] {
            let (mut e, _) = ready_with(fee_options(robinhood, BuilderFee::Rate(rate)));
            place(&mut e, vec![limit()]);
            approve_up_to(&mut e, robinhood, rate);
            let account = if robinhood { 47296 } else { 158385 };
            assert_eq!(signed_fees(&mut e), json!({"1":account,"2":rate,"3":0}));

            let (mut e, _) = ready_with(fee_options(robinhood, BuilderFee::Rate(rate)));
            place(&mut e, vec![limit()]);
            approve_up_to(&mut e, robinhood, rate - 1);
            assert!(failure(&mut e).contains("Approve Builder Fee"));
        }
    }
}

/// A charged spot fill would fail that day's fee ingest.
#[test]
fn no_rate_reaches_a_spot_order_because_spot_symbols_are_refused_before_any_request() {
    let meta = META.replace(
        r#""order_book_details":["#,
        r#""order_book_details":[{"market_id":2048,"symbol":"ETH/USDC","status":"active","market_type":"spot","supported_size_decimals":3,"supported_price_decimals":2,"min_base_amount":"0.001","min_quote_amount":"1"},"#,
    );
    let (mut e, _) = ready_with_meta(fee_options(false, BuilderFee::Rate(100)), &meta);
    let spot = json!({"symbol":"ETH/USDC","type":"limit","side":"buy","amount":0.2,"price":90});
    place(&mut e, vec![order(spot)]);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. })))
    );
}

#[test]
fn a_zero_or_unknown_rate_signs_without_attributes_tier_or_approval() {
    for robinhood in [false, true] {
        for fee in [BuilderFee::Unknown, BuilderFee::Rate(0)] {
            let (mut e, _) = ready_with(fee_options(robinhood, fee));
            // `begin` finds the nonce read first: no fee gate ran.
            let sent = begin(&mut e, vec![limit()]);
            assert!(wire(&sent).get("L2TxAttributes").is_none(), "{fee:?}");
        }
    }
}

#[test]
fn a_rate_read_late_applies_to_the_next_order_and_not_the_one_being_signed() {
    let set = |e: &mut Engine<Lighter>, fee| {
        e.handle(NOW, Event::Command(Command::SetBuilderFee { fee }));
    };
    let (mut e, _) = ready_with(fee_options(false, BuilderFee::Unknown));
    place(&mut e, vec![limit()]);
    let nonce = http(&mut e, "nextNonce");
    set(&mut e, BuilderFee::Rate(100));
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let first = http(&mut e, "sendTx");
    assert!(wire(&first).get("L2TxAttributes").is_none());
    ack(&mut e, &first);

    // A later failed read keeps the known rate.
    set(&mut e, BuilderFee::Unknown);
    place(&mut e, vec![limit()]);
    approve_up_to(&mut e, false, 100);
    set(&mut e, BuilderFee::Rate(500));
    let sent = http(&mut e, "sendTx");
    assert_eq!(
        wire(&sent)["L2TxAttributes"],
        json!({"1":158385,"2":100,"3":0})
    );
}

#[test]
fn a_nonce_retry_of_a_builder_fee_exempt_order_stays_unattributed() {
    // The 21104 retry re-signs from the job's latched decision.
    let (mut e, _) = ready_with(exempt_options(false));
    let first = begin(&mut e, vec![limit()]);
    assert!(wire(&first).get("L2TxAttributes").is_none());
    reply(
        &mut e,
        &first,
        200,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    let later = NOW + 5_000.0;
    let t = timer(&mut e);
    e.handle(later, Event::TimerFired { timer: t });
    let nonce = http_at(&mut e, later, "nextNonce");
    reply_at(&mut e, later, &nonce, 200, r#"{"code":200,"nonce":20}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, later);
    let mut sent = out.iter().filter_map(|a| match a {
        Action::Http(r) => Some(r),
        _ => None,
    });
    let retry = sent.next().expect("the one retry");
    assert!(retry.url.contains("sendTx"), "{out:?}");
    assert!(sent.next().is_none(), "{out:?}");
    assert_eq!(wire(retry)["Nonce"], 20);
    assert!(wire(retry).get("L2TxAttributes").is_none());
}

#[test]
fn decoded_unknown_uses_closed_fields() {
    for (status, body) in [
        (200, "not json"),
        (200, r#"{"code":23000,"message":"quota"}"#),
    ] {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        reply(&mut e, &r, status, body);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let events: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(ev)) if ev.code == "order.outcome_unknown" => Some(ev),
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1);
        let mut keys: Vec<_> = events[0].fields.iter().map(|(k, _)| *k).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "command",
                "outcome",
                "placedOrderIds",
                "request",
                "status",
                "unknownIndices"
            ],
            "{body}: {:?}",
            events[0]
        );
    }
}

#[test]
fn review_venue_decoded_unknown_uses_the_closed_nx_projection() {
    for body in ["not json", r#"{"code":23000,"message":"quota"}"#] {
        let (mut e, _) = ready_unattributed();
        let r = begin(&mut e, vec![limit()]);
        reply(&mut e, &r, 200, body);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let events: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1, "{body}");
        let event = events[0];
        let mut keys: Vec<_> = event.fields.iter().map(|(key, _)| *key).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "command",
                "outcome",
                "placedOrderIds",
                "request",
                "status",
                "unknownIndices"
            ],
            "{body}: NX #9262 closed field set, got {event:?}"
        );
        assert!(event.fields.contains(&("command", "command.7".into())));
        assert!(
            event
                .fields
                .contains(&("request", r.id.0.to_string().into()))
        );
        assert_eq!(event.level, safe_cex_engine::Level::Warn);
        assert!(safe_cex_engine::error::carries_guidance(
            &event.message,
            safe_cex_engine::UNKNOWN_OUTCOME_TEXT
        ));
    }
}

#[test]
fn review_decoded_setting_unknown_is_request_correlated_once() {
    for body in ["not json", r#"{"code":23000,"message":"quota"}"#] {
        let (mut e, _) = ready_unattributed();
        e.handle(
            NOW,
            Event::Command(Command::SetLeverage {
                command: 8,
                symbol: "ETH".into(),
                leverage: 12.0,
                side: None,
            }),
        );
        let nonce = http(&mut e, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let write = http(&mut e, "sendTx");
        reply(&mut e, &write, 200, body);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error }) if error.outcome == Some(Outcome::Unknown))), "{body}: {actions:?}");
        let events: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1, "{body}: {events:?}");
        assert!(events[0].fields.contains(&("command", "command.8".into())));
        assert!(
            events[0]
                .fields
                .contains(&("request", write.id.0.to_string().into()))
        );
        assert!(events[0].fields.contains(&("status", 200u16.into())));
    }
}

/// The account stream maps client index 42 to native order 99, then a snapshot
/// replaces the rows. With `lost_42`, native order 42 (a different order) is kept as
/// a lost copy; without it, 42 names only the placement.
fn client_index_42_maps_to_native_99(lost_42: bool) -> Engine<Lighter> {
    let (mut e, socket) = ready_unattributed();
    assert!(e.store().order("42").is_some(), "native order 42 rests");
    let row = json!({"order_index":"99","client_order_index":"42","market_id":1,"status":"open","type":"limit",
        "time_in_force":1,"is_ask":false,"initial_base_amount":"2","filled_base_amount":"0",
        "remaining_base_amount":"2","price":"90"});
    message(
        &mut e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":[row]}}).to_string(),
    );
    let mapped = e.store().order("99").expect("stream row").clone();
    e.store_mut().set_orders(vec![mapped]);
    if !lost_42 {
        e.store_mut().forget_lost_orders(&["42"]);
    }
    assert_eq!(e.store().lost_order("42").is_some(), lost_42);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["42".into()],
        }),
    );
    e
}

/// A lost copy of native order 42 never replaces client index 42's mapping: the
/// mapping wins, as before TEAL-303, so the cancel signs 99 and never 42.
#[test]
fn a_lost_native_row_never_overrides_a_different_orders_client_index() {
    let mut e = client_index_42_maps_to_native_99(true);
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let cancel = http(&mut e, "sendTx");
    assert_eq!(param(&cancel, "tx_type"), "15");
    assert_eq!(wire(&cancel)["Index"], 99);
    assert!(e.store().lost_order("42").is_some(), "42 is untouched");
}

/// Control: with no other order claiming 42, the client index cancels native 99.
#[test]
fn a_client_index_cancel_without_a_colliding_row_signs_its_native_order() {
    let mut e = client_index_42_maps_to_native_99(false);
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let cancel = http(&mut e, "sendTx");
    assert_eq!(param(&cancel, "tx_type"), "15");
    assert_eq!(wire(&cancel)["Index"], 99);
}

const NAMED_NATIVE: &str = "2533274198957701";

/// Places one limit, then the account stream names its native order: returns its
/// client index (the id `PlaceOrders` returned).
fn placed_and_named(e: &mut Engine<Lighter>, socket: safe_cex_engine::SocketId) -> String {
    let r = begin(e, vec![limit()]);
    ack(e, &r);
    let client = wire(&r)["ClientOrderIndex"].as_u64().unwrap().to_string();
    let row = json!({"order_index":NAMED_NATIVE,"client_order_index":client,"market_id":1,"status":"open",
        "type":"limit","time_in_force":1,"is_ask":false,"initial_base_amount":"0.2","filled_base_amount":"0",
        "remaining_base_amount":"0.2","price":"90"});
    message(
        e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":[row]}}).to_string(),
    );
    assert!(
        e.store().order(NAMED_NATIVE).is_some(),
        "the stream names it"
    );
    client
}

/// Cancels `id` at `now`; returns the order index the signed cancel names.
fn cancel_signs(e: &mut Engine<Lighter>, now: f64, id: &str) -> Value {
    e.handle(
        now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec![id.into()],
        }),
    );
    let mut actions = safe_cex_engine::test_support::prepared_actions(e, now);
    if let Some(nonce) = actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.contains("nextNonce") => Some(r.clone()),
        _ => None,
    }) {
        reply_at(e, now, &nonce, 200, r#"{"code":200,"nonce":20}"#);
        actions = safe_cex_engine::test_support::prepared_actions(e, now);
    }
    let cancel = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("sendTx") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no signed cancel: {actions:?}"));
    assert_eq!(param(&cancel, "tx_type"), "15");
    wire(&cancel)["Index"].clone()
}

/// A snapshot without the placement row keeps it as a lost copy under its client
/// index. That copy is the placement itself, so cancelling the returned id signs
/// the native order the stream named.
#[test]
fn a_kept_copy_of_our_placement_row_cancels_its_named_native_order() {
    let (mut e, socket) = ready_unattributed();
    let client = placed_and_named(&mut e, socket);
    let named = e.store().order(NAMED_NATIVE).unwrap().clone();
    e.store_mut().set_orders(vec![named]);
    assert!(e.store().order(&client).is_none());
    assert!(
        e.store().lost_order(&client).is_some(),
        "kept as a lost copy"
    );
    assert_eq!(
        cancel_signs(&mut e, NOW, &client),
        NAMED_NATIVE.parse::<u64>().unwrap()
    );
}

/// The same in sequence: the census the acknowledgement requests answers after the
/// stream names the order, and lists only its native row.
#[test]
fn a_post_write_census_keeps_the_returned_id_cancelling_its_native_order() {
    let (mut e, socket) = ready_unattributed();
    place(&mut e, vec![limit()]);
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let send = http(&mut e, "sendTx");
    let client = wire(&send)["ClientOrderIndex"]
        .as_u64()
        .unwrap()
        .to_string();
    reply(
        &mut e,
        &send,
        200,
        r#"{"code":200,"tx_hash":"transaction-hash"}"#,
    );
    let acked = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    let rest = answer_proofs(&mut e, NOW, acked, "open");
    let census = rest
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("accountActiveOrders") => Some(r),
            _ => None,
        })
        .expect("post-write census");
    let row = json!({"order_index":NAMED_NATIVE,"client_order_index":client,"market_id":1,"status":"open",
        "type":"limit","time_in_force":1,"is_ask":false,"initial_base_amount":"0.2","filled_base_amount":"0",
        "remaining_base_amount":"0.2","price":"90"});
    message(
        &mut e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":[row.clone()]}}).to_string(),
    );
    let listed = json!({"code":200,"orders":[row]}).to_string();
    reply(&mut e, &census, 200, &listed);
    // The stream outran that census, so a follow-up census reads again.
    let mut now = NOW;
    let follow_up = loop {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, now);
        if let Some(read) = actions.iter().find_map(|a| match a {
            Action::Http(r) if r.url.contains("accountActiveOrders") => Some(r.clone()),
            _ => None,
        }) {
            break read;
        }
        let (timer, at) = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or_else(|| panic!("no follow-up census: {actions:?}"));
        now = at;
        e.handle(now, Event::TimerFired { timer });
    };
    reply_at(&mut e, now, &follow_up, 200, &listed);
    assert!(e.store().order(&client).is_none(), "the census drops it");
    assert!(
        e.store().lost_order(&client).is_some(),
        "kept as a lost copy"
    );
    assert_eq!(
        cancel_signs(&mut e, now, &client),
        NAMED_NATIVE.parse::<u64>().unwrap()
    );
}

/// Cancels `id` at `now` expecting a refusal: nothing is signed, and the refusal
/// is NotSent.
fn cancel_refused(e: &mut Engine<Lighter>, now: f64, id: &str) -> String {
    e.handle(
        now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec![id.into()],
        }),
    );
    let actions = safe_cex_engine::test_support::prepared_actions(e, now);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx") || r.url.contains("nextNonce"))),
        "nothing is signed: {actions:?}"
    );
    let failed = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("refused: {actions:?}"));
    assert_eq!(failed.outcome, Some(Outcome::NotSent), "{failed:?}");
    failed.message
}

/// A different native order later arrives under our placement's client index, then a
/// snapshot drops both. The returned id still maps to the named native order, whose
/// row is gone, so the cancel is refused unsent exactly as before TEAL-303; neither
/// lost copy is signed.
#[test]
fn a_stale_placement_id_never_routes_a_different_native_orders_cancel() {
    let (mut e, socket) = ready_unattributed();
    let client = placed_and_named(&mut e, socket);
    let other = json!({"order_index":client,"client_order_index":0,"market_id":1,"status":"open",
        "type":"limit","time_in_force":1,"is_ask":false,"initial_base_amount":"0.3","filled_base_amount":"0",
        "remaining_base_amount":"0.3","price":"95"});
    message(
        &mut e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":[other]}}).to_string(),
    );
    assert_eq!(
        e.store().order(&client).unwrap().price,
        95.0,
        "the native row"
    );
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order(&client).is_some());
    assert!(e.store().lost_order(NAMED_NATIVE).is_some());
    let message = cancel_refused(&mut e, NOW, &client);
    assert!(message.contains("has no row yet"), "{message}");
    assert!(e.store().lost_order(&client).is_some());
    assert!(e.store().lost_order(NAMED_NATIVE).is_some());
}

/// The bounded client mapping table cycles while our placement's row is a lost copy;
/// a later stream row restores the mapping, and the returned id signs its native order.
#[test]
fn a_cycled_client_mapping_keeps_the_returned_id_cancelling_its_native_order() {
    let (mut e, socket) = ready_unattributed();
    let client = placed_and_named(&mut e, socket);
    let named = e.store().order(NAMED_NATIVE).unwrap().clone();
    e.store_mut().set_orders(vec![named]);
    assert!(e.store().lost_order(&client).is_some());
    let others: Vec<Value> = (0..1_001u64)
        .map(|i| {
            json!({"order_index":(3_000_000_000_000_000 + i).to_string(),"client_order_index":(1_000 + i).to_string(),
                "market_id":1,"status":"open","type":"limit","time_in_force":1,"is_ask":false,
                "initial_base_amount":"0.1","filled_base_amount":"0","remaining_base_amount":"0.1","price":"80"})
        })
        .collect();
    message(
        &mut e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":others}}).to_string(),
    );
    assert!(
        e.store().lost_order(&client).is_some(),
        "the copy outlives the cycle"
    );
    let row = json!({"order_index":NAMED_NATIVE,"client_order_index":client,"market_id":1,"status":"open",
        "type":"limit","time_in_force":1,"is_ask":false,"initial_base_amount":"0.2","filled_base_amount":"0",
        "remaining_base_amount":"0.2","price":"90"});
    message(
        &mut e,
        socket,
        NOW,
        &json!({"channel":"account_all_orders:718895","orders":{"1":[row]}}).to_string(),
    );
    assert_eq!(
        cancel_signs(&mut e, NOW, &client),
        NAMED_NATIVE.parse::<u64>().unwrap()
    );
}

/// TEAL-303: an id with no current row and no client mapping cancels through its
/// lost copy.
#[test]
fn an_unmapped_id_with_only_a_lost_copy_cancels_through_it() {
    let (mut e, _socket) = ready_unattributed();
    assert!(e.store().order("42").is_some(), "native order 42 rests");
    e.store_mut().set_orders(vec![]);
    assert!(e.store().order("42").is_none());
    assert!(e.store().lost_order("42").is_some(), "kept as a lost copy");
    assert_eq!(cancel_signs(&mut e, NOW, "42"), 42);
}

fn failed_error(e: &mut Engine<Lighter>, now: f64) -> Option<safe_cex_engine::VenueError> {
    safe_cex_engine::test_support::prepared_actions(e, now)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
}

/// Sends one cancel transaction: answers the nonce read with `nonce` if the engine
/// asks for one, and returns the signed sendTx.
fn cancel_send(e: &mut Engine<Lighter>, now: f64, nonce: u64) -> HttpRequest {
    let mut actions = safe_cex_engine::test_support::prepared_actions(e, now);
    if let Some(read) = actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.contains("nextNonce") => Some(r.clone()),
        _ => None,
    }) {
        let body = format!(r#"{{"code":200,"nonce":{nonce}}}"#);
        reply_at(e, now, &read, 200, &body);
        actions = safe_cex_engine::test_support::prepared_actions(e, now);
    }
    let send = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("sendTx") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no signed cancel: {actions:?}"));
    assert_eq!(param(&send, "tx_type"), "15");
    assert_eq!(wire(&send)["Nonce"], nonce);
    send
}

fn fire_pace(e: &mut Engine<Lighter>, at: f64) {
    let t = timer(e);
    e.handle(at, Event::TimerFired { timer: t });
}

/// TEALSTREET-NEXT-FC5: another session on the same API key takes nonces between
/// this engine's writes. Every transaction of a multi-order cancel must recover its
/// own stale nonce; the one resync used to be spent for the whole command, so the
/// second cancel's `21104 invalid nonce` failed it.
#[test]
fn every_cancel_of_a_multi_order_cancel_resyncs_its_own_stale_nonce() {
    let (mut e, _) = ready_unattributed();
    let mut second = e.store().order("42").unwrap().clone();
    second.id = "43".into();
    let first = e.store().order("42").unwrap().clone();
    e.store_mut().set_orders(vec![first, second]);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["42".into(), "43".into()],
        }),
    );
    let refused = r#"{"code":21104,"message":"invalid nonce"}"#;
    let send = cancel_send(&mut e, NOW, 10);
    assert_eq!(wire(&send)["Index"], 42);
    reply(&mut e, &send, 200, refused);
    fire_pace(&mut e, NOW + 150.0);
    let send = cancel_send(&mut e, NOW + 150.0, 11);
    assert_eq!(wire(&send)["Index"], 42);
    reply_at(
        &mut e,
        NOW + 150.0,
        &send,
        200,
        r#"{"code":200,"tx_hash":"cancel-42"}"#,
    );
    fire_pace(&mut e, NOW + 250.0);
    // The other session took 12 as well.
    let send = cancel_send(&mut e, NOW + 250.0, 12);
    assert_eq!(wire(&send)["Index"], 43);
    reply_at(&mut e, NOW + 250.0, &send, 200, refused);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 250.0);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. }))),
        "the second cancel's stale nonce failed the command: {actions:?}"
    );
    let t = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 400.0 => Some(*timer),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no resync wait: {actions:?}"));
    e.handle(NOW + 400.0, Event::TimerFired { timer: t });
    let send = cancel_send(&mut e, NOW + 400.0, 13);
    assert_eq!(wire(&send)["Index"], 43);
    reply_at(
        &mut e,
        NOW + 400.0,
        &send,
        200,
        r#"{"code":200,"tx_hash":"cancel-43"}"#,
    );
    assert!(
        safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 400.0)
            .into_iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. })))
    );
}

/// An acknowledged cancel may have landed, so a later cancel of the same command
/// that exhausts its 21104 retry keeps the plain refusal: no "try again", no cause.
#[test]
fn a_final_nonce_refusal_after_an_acknowledged_cancel_never_says_try_again() {
    let (mut e, _) = ready_unattributed();
    let mut second = e.store().order("42").unwrap().clone();
    second.id = "43".into();
    let first = e.store().order("42").unwrap().clone();
    e.store_mut().set_orders(vec![first, second]);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["42".into(), "43".into()],
        }),
    );
    let refused = r#"{"code":21104,"message":"invalid nonce"}"#;
    let send = cancel_send(&mut e, NOW, 10);
    assert_eq!(wire(&send)["Index"], 42);
    reply(&mut e, &send, 200, r#"{"code":200,"tx_hash":"cancel-42"}"#);
    fire_pace(&mut e, NOW + 100.0);
    let send = cancel_send(&mut e, NOW + 100.0, 11);
    assert_eq!(wire(&send)["Index"], 43);
    reply_at(&mut e, NOW + 100.0, &send, 200, refused);
    fire_pace(&mut e, NOW + 250.0);
    let send = cancel_send(&mut e, NOW + 250.0, 12);
    assert_eq!(wire(&send)["Index"], 43);
    reply_at(&mut e, NOW + 250.0, &send, 200, refused);
    let error = failed_error(&mut e, NOW + 250.0).expect("command rejection");
    assert_eq!(error.cause_code, None, "{error:?}");
    assert!(!error.message.contains("Try again"), "{error:?}");
    assert!(
        !requests_at(&mut e, NOW + 1_000.0)
            .iter()
            .any(|r| r.url.contains("sendTx")),
        "never a third send"
    );
}

/// A write queued behind an unproven placement waits for it and takes the next
/// local nonce: one engine never signs two transactions concurrently.
#[test]
fn a_cancel_issued_during_a_placement_waits_and_takes_the_next_nonce() {
    let (mut e, _) = ready_unattributed();
    let placement = begin(&mut e, vec![limit()]);
    assert_eq!(wire(&placement)["Nonce"], 10);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["42".into()],
        }),
    );
    assert!(
        !requests(&mut e).iter().any(|r| r.url.contains("sendTx")),
        "the cancel waits for the placement's reply"
    );
    ack(&mut e, &placement);
    let mut timers = Timers::new();
    let actions = advance(&mut e, &mut timers, NOW + 1_000.0);
    let cancel = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("sendTx") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no cancel: {actions:?}"));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("nextNonce"))),
        "the local sequence continues"
    );
    assert_eq!(param(&cancel, "tx_type"), "15");
    assert_eq!(wire(&cancel)["Nonce"], 11);
}

/// A modify answered 21104 is never resent; its journal keeps Lighter's own words
/// while the user sees the presented refusal.
#[test]
fn a_modify_nonce_refusal_keeps_the_venue_text() {
    let (mut e, _) = ready_unattributed();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(92.0),
            amount: None,
        }),
    );
    let nonce = http(&mut e, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let send = http(&mut e, "sendTx");
    assert_eq!(param(&send, "tx_type"), "17");
    reply(
        &mut e,
        &send,
        200,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    let error = failed_error(&mut e, NOW).expect("command rejection");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.venue_message.as_deref(),
        Some("invalid nonce"),
        "{error:?}"
    );
    assert!(
        error.message.starts_with("Lighter order not changed: "),
        "{error:?}"
    );
    assert!(
        !requests_at(&mut e, NOW + 1_000.0)
            .iter()
            .any(|r| r.url.contains("sendTx") || r.url.contains("nextNonce")),
        "a modify is never resent"
    );
}

/// A batch answered 21104 may have had some transactions accepted: Unknown, never
/// resent, and no expected-refusal cause.
#[test]
fn a_batch_answered_21104_is_unknown_and_never_resent() {
    let (mut e, _) = ready_unattributed();
    let send = begin(&mut e, vec![limit(), limit()]);
    assert!(send.url.contains("sendTxBatch"), "{}", send.url);
    reply(
        &mut e,
        &send,
        200,
        r#"{"code":21104,"message":"invalid nonce"}"#,
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no terminal: {actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms < NOW + 500.0)),
        "no resync wait"
    );
    assert!(
        !requests_at(&mut e, NOW + 1_000.0)
            .iter()
            .any(|r| r.url.contains("sendTx") || r.url.contains("nextNonce")),
        "a batch is never resent"
    );
}

#[test]
fn a_lost_writes_log_event_holds_only_cleaned_text() {
    let (mut e, _) = ready_unattributed();
    let r = begin(&mut e, vec![limit()]);
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "connection reset signature=madeupvalue",
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    let logged = safe_cex_engine::test_support::logged_without(
        safe_cex_engine::test_support::log_events(&actions),
        "madeupvalue",
    );
    assert!(
        logged
            .iter()
            .all(|text| text.ends_with("Check your open orders before trying again.")),
        "{logged:?}"
    );
}
