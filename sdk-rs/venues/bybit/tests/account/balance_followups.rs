use super::*;

fn wallet_push(h: &mut Harness) {
    let wallet: serde_json::Value = serde_json::from_str(WALLET).unwrap();
    h.message(
        "/v5/private",
        &serde_json::json!({"topic": "wallet", "data": wallet["result"]["list"]}).to_string(),
    );
}

fn position(h: &mut Harness, row: &serde_json::Value, rest: bool) {
    if rest {
        h.advance(POLL_MS);
        respond_positions(h, &snapshot_page(std::slice::from_ref(row)));
    } else {
        h.now += 100.0;
        h.message(
            "/v5/private",
            &serde_json::json!({"topic": "position", "data": [row]}).to_string(),
        );
    }
}

fn row(size: &str, side: &str, mark: &str, pnl: &str) -> serde_json::Value {
    let frame: serde_json::Value = serde_json::from_str(&position_frame(size)).unwrap();
    let mut row = frame["data"][0].clone();
    row["side"] = side.into();
    row["markPrice"] = mark.into();
    row["unrealisedPnl"] = pnl.into();
    row
}

#[test]
fn unanchored_rows_keep_venue_balance_across_marks_and_wallets() {
    for rest in [false, true] {
        for invalid in [None, Some(""), Some("0")] {
            let mut h = ready();
            h.now += 100.0;
            mark(&mut h, "snapshot", "96000");
            let mut row = row("0.01", "Buy", "96000", "10");
            if let Some(invalid) = invalid {
                row["markPrice"] = invalid.into();
            } else {
                row.as_object_mut().unwrap().remove("markPrice");
            }
            position(&mut h, &row, rest);
            for price in ["97000", "94000"] {
                h.now += 100.0;
                mark(&mut h, "delta", price);
                assert_balance(&h, (1000.5, 10.0, 100.0, 915.5));
                wallet_push(&mut h);
                assert_balance(&h, (1000.5, 10.0, 100.0, 915.5));
            }
        }
    }
}

#[test]
fn an_unanchored_usdc_row_keeps_venue_pnl_instead_of_synthesizing_an_anchor() {
    let mut h = ready_usdc();
    let mut row: serde_json::Value = serde_json::from_str(ETHPERP).unwrap();
    row.as_object_mut().unwrap().remove("markPrice");
    row["unrealisedPnl"] = "17".into();
    h.advance(POLL_MS);
    h.respond(
        "/v5/position/list?category=linear&settleCoin=USDT",
        200,
        EMPTY_LIST,
    );
    h.respond(
        "/v5/position/list?category=linear&settleCoin=USDC",
        200,
        &snapshot_page(&[row]),
    );
    assert_balance(&h, (1010.5, 17.0, 100.0, 915.5));
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert_balance(&h, (993.5, 17.0, 100.0, 915.5));
    h.now += 100.0;
    h.message(
        PUBLIC_LINEAR,
        r#"{"topic":"tickers.ETHPERP","type":"snapshot","data":{"symbol":"ETHPERP","markPrice":"3100"}}"#,
    );
    assert_balance(&h, (993.5, 17.0, 100.0, 915.5));
}

#[test]
fn added_contracts_do_not_inherit_earlier_mark_moves() {
    for rest in [false, true] {
        for (side, at, next) in [("Buy", "97000", "98000"), ("Sell", "95000", "94000")] {
            let mut h = ready();
            position(&mut h, &row("0.01", side, "96000", "10"), false);
            wallet_push(&mut h);
            h.now += 100.0;
            mark(&mut h, "snapshot", at);
            assert_balance(&h, (1000.5, 20.0, 100.0, 925.5));
            position(&mut h, &row("0.02", side, at, "20"), rest);
            assert_balance(&h, (1000.5, 20.0, 100.0, 925.5));
            h.now += 100.0;
            mark(&mut h, "delta", next);
            assert_balance(&h, (1000.5, 40.0, 100.0, 945.5));
            // Repeated rows cannot rebase away the accumulated adjustment.
            position(&mut h, &row("0.02", side, next, "40"), false);
            assert_balance(&h, (1000.5, 40.0, 100.0, 945.5));
            // Half closes: only the remaining half's mark adjustment is carried.
            position(&mut h, &row("0.01", side, next, "20"), false);
            assert_balance(&h, (1000.5, 20.0, 100.0, 930.5));
            wallet_push(&mut h);
            assert_balance(&h, (990.5, 20.0, 100.0, 915.5));
        }
    }
}

#[test]
fn a_oneway_reversal_starts_its_mark_adjustment_at_the_new_row() {
    let mut h = ready();
    h.now += 100.0;
    mark(&mut h, "snapshot", "97000");
    position(&mut h, &row("0.02", "Sell", "97000", "0"), false);
    assert_balance(&h, (1000.5, 0.0, 100.0, 915.5));
    h.now += 100.0;
    mark(&mut h, "delta", "96000");
    assert_balance(&h, (1000.5, 20.0, 100.0, 935.5));
}
