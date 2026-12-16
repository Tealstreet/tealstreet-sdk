//! Functional amend contracts independent of the temporary TypeScript oracle.

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use safe_cex_enforced_risk::{decide_opening_amend, decide_stop_edit};
use serde_json::json;
use std::rc::Rc;

fn book(side: PositionSide, entry: bool) -> Book {
    let long = side == PositionSide::Long;
    let order_side = if long { "buy" } else { "sell" };
    let exit_side = if long { "sell" } else { "buy" };
    let mut rows = vec![
        json!({ "id":"stop", "status":"open", "symbol":"SYM", "type":"stop_market", "side":exit_side, "price": if long {90} else {110}, "amount":0,"filled":0,"remaining":0,"reduceOnly":true,"lastUpdate":0 }),
    ];
    if entry {
        rows.push(json!({ "id":"entry", "status":"open", "symbol":"SYM", "type":"limit", "side":order_side, "price": if long {95} else {105}, "amount":0.5,"filled":0,"remaining":0.5,"reduceOnly":false,"lastUpdate":0 }));
    }
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({ "market": {"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.5,"amount":0.25},"takerFee":0},"balanceInQuote":true })).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":20},"bufferBps":0}),
    )
    .unwrap();
    Book {
        ctx,policy,adjusted_balance:1000.0,
        positions:vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":100,"contracts":1,"notional":100,"extra":{"contractsNative":1}})).unwrap()],
        positions_loaded:true,
        orders:rows.into_iter().map(|row| Rc::new(serde_json::from_value(row).unwrap())).collect(),
        native_remaining:Rc::new(|row: &Rc<Order>| row.remaining), reference_price:Some(100.0),lot_step:Some(0.25),planned_stops:None,farthest_brackets:PerSide::default(),reduce_only_market:true,attached_stop_on_resting:false,entry_stop_replacement_of:None,bracket_stop_of:Some(Rc::new(|_| Some(None))),known_stops_of:None,bracket_unread_of:None,leg_of:None,worst_fill_of:None,extra_entries:None,reservation_of:None,frozen_max_loss:None,auto_stop_max_adverse_move_bps:None,
    }
}

fn edit(side: PositionSide, to: f64) -> StopEdit {
    StopEdit {
        order_id: "stop".into(),
        from_price: if side == PositionSide::Long {
            90.0
        } else {
            110.0
        },
        to_price: if side == PositionSide::Long {
            to
        } else {
            200.0 - to
        },
        from_native_size: None,
        to_native_size: None,
        reduce_only: Some(true),
    }
}

#[test]
fn farther_snaps_but_a_closer_stranding_an_entry_does_not_pass() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let plain = book(side, false);
        let decision = decide_stop_edit(&plain, side, &edit(side, 70.0), AmendMode::Snap);
        assert!(
            matches!(decision,StopEditDecision::Snap(snap) if snap.price==if side==PositionSide::Long {80.0} else {120.0})
        );
        let resting = book(side, true);
        assert!(
            matches!(decide_stop_edit(&resting,side,&edit(side,96.0),AmendMode::Refuse),StopEditDecision::Refuse(refuse) if refuse.reason==StopEditRefusal::BeyondLastStop)
        );
        let close = decide_stop_edit(&resting, side, &edit(side, 100.0), AmendMode::Refuse);
        assert!(
            matches!(close,StopEditDecision::Allow(StopEditAllow { warning:Some(warning) }) if warning.entries.len()==1 && warning.entries[0].order_id.as_deref()==Some("entry"))
        );
    }
}

#[test]
fn larger_entry_is_capped_and_smaller_same_terms_pass_without_positions() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut book = book(side, true);
        let price = if side == PositionSide::Long {
            95.0
        } else {
            105.0
        };
        let amend = OpeningAmend {
            order_id: "entry".into(),
            to_price: price,
            to_native_size: 4.0,
            to_limit_price: None,
        };
        assert!(
            matches!(decide_opening_amend(&book,&amend,AmendMode::Refuse),OpeningAmendDecision::Cap(cap) if cap.adjusted==safe_cex_enforced_risk::messages::AmendAdjusted::Size && cap.native_size==2.0)
        );
        book.positions_loaded = false;
        assert_eq!(
            decide_opening_amend(
                &book,
                &OpeningAmend {
                    to_native_size: 0.25,
                    ..amend
                },
                AmendMode::Refuse
            ),
            OpeningAmendDecision::Allow
        );
    }
}
