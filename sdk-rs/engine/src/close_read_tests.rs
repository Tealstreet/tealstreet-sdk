use super::*;
use crate::CommandId;
use crate::model::OrderStatus;
use crate::order_locks::Admission;

fn store() -> Store {
    let market = |symbol: &str, contract_size: f64, is_spot: bool| {
        serde_json::from_value(serde_json::json!({
            "id": symbol, "symbol": symbol, "base": symbol, "quote": "USD", "active": true,
            "isSpot": is_spot, "contractSize": contract_size,
            "precision": {"amount": 1, "price": 1},
            "limits": {"amount": {"min": 1, "max": 1000}, "leverage": {"min": 1, "max": 10}}
        }))
        .unwrap()
    };
    let mut inverse: Market = market("INV", 100., false);
    inverse.is_inverse = Some(true);
    let mut store = Store::default();
    store.set_markets(vec![
        inverse,
        market("XRP", 1., false),
        market("TEN", 10., false),
        market("SPOT", 1., true),
    ]);
    store
}

fn order(symbol: &str, kind: &str, side: &str, amount: f64, reduce_only: bool) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": symbol, "type": kind, "side": side, "amount": amount, "price": 1,
        "reduceOnly": reduce_only
    }))
    .unwrap()
}

fn close(symbol: &str, amount: f64) -> PlaceOrderOpts {
    order(symbol, "market", "sell", amount, true)
}

fn stop(symbol: &str, amount: f64) -> PlaceOrderOpts {
    order(symbol, "stop_market", "sell", amount, true)
}

fn place(command: CommandId, orders: Vec<PlaceOrderOpts>) -> Command {
    Command::PlaceOrders { command, orders }
}

/// `orders` went out at `at` and never got an answer.
fn unconfirmed(at: f64, orders: Vec<PlaceOrderOpts>) -> OrderLocks {
    let mut locks = OrderLocks::fencing_placements(true);
    locks.clock = at;
    (locks.admit_unscoped(&place(1, orders), &store(), Admission::default())).unwrap();
    locks.settle_mark(1, true);
    locks
}

fn opening(symbol: &str) -> OrderLocks {
    unconfirmed(100., vec![order(symbol, "limit", "buy", 1., false)])
}

fn read(asked_at: f64, open: &[(&str, &str, f64)], skipped: &[&str]) -> PositionsRead {
    let open: Vec<_> = (open.iter())
        .map(|(symbol, side, contracts)| {
            serde_json::json!({"symbol": symbol, "side": side, "contracts": contracts})
        })
        .collect();
    let body = serde_json::json!({"skipped": skipped, "open": open}).to_string();
    PositionsRead::parse(asked_at, &body).unwrap()
}

fn ask(
    locks: &OrderLocks,
    orders: Vec<PlaceOrderOpts>,
    read: &PositionsRead,
) -> (Beside, Vec<f64>) {
    let mut command = place(9, orders);
    let mut reads = Reads {
        last: Some(read.clone()),
        ..Reads::default()
    };
    let said = beside(&store(), locks, &mut command, &mut reads, 1_000.);
    let Command::PlaceOrders { orders, .. } = command else {
        unreachable!()
    };
    (said, orders.iter().map(|order| order.amount).collect())
}

#[test]
fn a_close_goes_out_with_no_more_than_the_read_left_open() {
    let locks = opening("XRP");
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    for (asked, sent) in [(8., 5.), (5., 5.), (2., 2.)] {
        assert_eq!(
            ask(&locks, vec![close("XRP", asked)], &five),
            (Beside::Closes, vec![sent])
        );
    }
    // 30 coins are three contracts of ten
    let locks = opening("TEN");
    let thirty = read(900., &[("TEN", "long", 30.)], &[]);
    assert_eq!(
        ask(&locks, vec![close("TEN", 9.)], &thirty),
        (Beside::Closes, vec![3.])
    );
}

/// Cut to what is open now, a stop would stay too small once the unconfirmed entry fills.
#[test]
fn an_order_that_rests_is_not_cut_while_the_position_may_still_grow() {
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    let limit = |amount| order("XRP", "limit", "sell", amount, true);
    // a stop-type order that may open is an entry too
    for entry in ["limit", "market", "conditional", "stop_market"] {
        let locks = unconfirmed(100., vec![order("XRP", entry, "buy", 3., false)]);
        for (rests, amount) in [(stop("XRP", 8.), 8.), (limit(8.), 8.)] {
            assert_eq!(
                ask(&locks, vec![rests], &five),
                (Beside::Fenced, vec![amount])
            );
        }
        // no more than is open, a whole-position stop, or gone at once
        for (order, sent) in [
            (stop("XRP", 5.), 5.),
            (stop("XRP", 0.), 0.),
            (limit(2.), 2.),
            (close("XRP", 8.), 5.),
        ] {
            assert_eq!(
                ask(&locks, vec![order], &five),
                (Beside::Closes, vec![sent])
            );
        }
    }
    // nothing can add to it: more than is open is never needed
    let locks = unconfirmed(100., vec![stop("XRP", 5.)]);
    assert_eq!(
        ask(&locks, vec![stop("XRP", 8.)], &five),
        (Beside::Closes, vec![5.])
    );
    assert_eq!(
        ask(&locks, vec![limit(8.)], &five),
        (Beside::Closes, vec![5.])
    );
}

#[test]
fn the_orders_of_one_command_share_what_is_open() {
    let locks = opening("XRP");
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    let both = vec![close("XRP", 3.), stop("XRP", 5.), close("XRP", 4.)];
    assert_eq!(ask(&locks, both, &five), (Beside::Closes, vec![3., 5., 2.]));
    let too_many = vec![close("XRP", 5.), close("XRP", 1.)];
    assert_eq!(
        ask(&locks, too_many, &five),
        (Beside::NothingOpen, vec![5., 1.])
    );
}

#[test]
fn a_read_that_cannot_tell_leaves_the_fence_as_it_is() {
    let locks = opening("XRP");
    let open = [("XRP", "long", 5.)];
    let fenced = |read: &PositionsRead| {
        assert_eq!(
            ask(&locks, vec![close("XRP", 5.)], read),
            (Beside::Fenced, vec![5.])
        );
    };
    fenced(&read(99., &open, &[])); // asked for before the unconfirmed order
    fenced(&read(1_001., &open, &[]));
    fenced(&read(900., &open, &["XRP"]));
    fenced(&read(900., &[], &["XRP"]));
    let mut command = place(9, vec![close("XRP", 5.)]);
    let mut reads = Reads::default();
    let mut ask_at = |reads: &mut Reads, now| beside(&store(), &locks, &mut command, reads, now);
    assert_eq!(ask_at(&mut reads, 1_000.), Beside::Fenced);
    reads.last = Some(read(900., &open, &[]));
    assert_eq!(ask_at(&mut reads, 901. + FRESH_MS), Beside::Fenced);
    assert_eq!(ask_at(&mut reads, 900. + FRESH_MS), Beside::Closes);
    for body in ["", "null", "{}", r#"{"skipped":[]}"#] {
        assert!(PositionsRead::parse(900., body).is_none(), "{body}");
    }
}

#[test]
fn a_position_that_is_gone_gets_no_close_or_stop() {
    let other_rows: [&[(&str, &str, f64)]; 3] =
        [&[], &[("XRP", "short", 5.)], &[("TEN", "long", 5.)]];
    for open in other_rows {
        let flat = read(900., open, &[]);
        for order in [close("XRP", 5.), stop("XRP", 5.)] {
            let locks = unconfirmed(100., vec![stop("XRP", 5.)]);
            assert_eq!(ask(&locks, vec![order], &flat).0, Beside::NothingOpen);
        }
    }
}

/// Flat now says nothing of a position the unconfirmed entry may still open: to call its stop
/// needless would hide that it has none.
#[test]
fn a_flat_read_beside_an_entry_that_may_still_fill_says_nothing() {
    let flat = read(900., &[], &[]);
    for entry in ["limit", "market", "conditional"] {
        let locks = unconfirmed(100., vec![order("XRP", entry, "buy", 1., false)]);
        for order in [stop("XRP", 5.), close("XRP", 5.)] {
            assert_eq!(ask(&locks, vec![order], &flat).0, Beside::Fenced, "{entry}");
        }
    }
    let mut anything = OrderLocks::fencing_placements(true);
    anything.fence(Some(&["XRP".to_owned()]));
    assert_eq!(
        ask(&anything, vec![stop("XRP", 5.)], &flat).0,
        Beside::Fenced
    );
}

fn position(mode: MarginType) -> crate::model::Position {
    crate::model::Position {
        id: "XRP".into(),
        symbol: "XRP".into(),
        side: PositionSide::Long,
        entry_price: 1.,
        notional: 5.,
        leverage: 1.,
        margin_type: Some(mode),
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts: 5.,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }
}

/// A venue can keep a cross and an isolated position on one side and list one of them. When that
/// one closes, the other takes its place, and a close meant for the first must not hit it.
#[test]
fn a_close_never_reaches_the_position_that_took_its_place() {
    let listed = |mode: MarginType| {
        let mut store = store();
        store.set_positions(vec![position(mode)]);
        store
    };
    let found = |mode: &str| {
        let row = r#"{"symbol":"XRP","side":"long","contracts":5,"marginType":"MODE"}"#;
        let body = format!(r#"{{"skipped":[],"open":[{}]}}"#, row.replace("MODE", mode));
        PositionsRead::parse(900., &body)
    };
    let locks = opening("XRP");
    let mut command = place(9, vec![close("XRP", 5.)]);
    let mut reads = Reads::default();
    let mut press =
        |store: &Store, reads: &mut Reads| beside(store, &locks, &mut command, reads, 1_000.);
    assert_eq!(
        press(&listed(MarginType::Cross), &mut reads),
        Beside::Fenced,
        "held back"
    );
    reads.last = found("isolated");
    assert_eq!(
        press(&listed(MarginType::Isolated), &mut reads),
        Beside::Fenced
    );
    // pressed again, it is meant for the one listed now
    reads.last = None;
    assert_eq!(
        press(&listed(MarginType::Isolated), &mut reads),
        Beside::Fenced
    );
    reads.last = found("isolated");
    assert_eq!(
        press(&listed(MarginType::Isolated), &mut reads),
        Beside::Closes
    );

    // the one it was meant for, or a read that does not name the mode
    let unnamed = || Some(read(900., &[("XRP", "long", 5.)], &[]));
    for answer in [found("cross"), unnamed()] {
        let mut reads = Reads::default();
        let cross = listed(MarginType::Cross);
        assert_eq!(press(&cross, &mut reads), Beside::Fenced);
        reads.last = answer;
        assert_eq!(press(&cross, &mut reads), Beside::Closes);
    }
    // nothing was listed when it was held
    let mut reads = Reads::default();
    assert_eq!(press(&store(), &mut reads), Beside::Fenced);
    reads.last = found("cross");
    assert_eq!(
        press(&listed(MarginType::Cross), &mut reads),
        Beside::Closes
    );

    // one whose read never came says nothing about a close much later
    let mut reads = Reads::default();
    let cross = listed(MarginType::Cross);
    let mut early = place(8, vec![close("XRP", 5.)]);
    let held = beside(
        &cross,
        &locks,
        &mut early,
        &mut reads,
        1_000. - WAIT_MS - 1.,
    );
    assert_eq!(held, Beside::Fenced);
    let isolated = listed(MarginType::Isolated);
    assert_eq!(press(&isolated, &mut reads), Beside::Fenced);
    reads.last = found("isolated");
    assert_eq!(press(&isolated, &mut reads), Beside::Closes);

    // two that wait together saw different ones: the read cannot say which is which
    let mut reads = Reads::default();
    for mode in [MarginType::Cross, MarginType::Isolated] {
        assert_eq!(press(&listed(mode), &mut reads), Beside::Fenced);
    }
    reads.last = found("isolated");
    for _ in 0..2 {
        assert_eq!(
            press(&listed(MarginType::Isolated), &mut reads),
            Beside::Fenced
        );
    }
}

#[test]
fn with_both_sides_open_each_close_takes_its_own_side() {
    let locks = opening("XRP");
    let both = read(900., &[("XRP", "long", 5.), ("XRP", "short", 2.)], &[]);
    assert_eq!(
        ask(&locks, vec![close("XRP", 9.)], &both),
        (Beside::Closes, vec![5.])
    );
}

#[test]
fn a_second_close_waits_for_the_first_but_a_stop_does_not() {
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    let limit = order("XRP", "limit", "sell", 2., true);
    for earlier in [
        close("XRP", 5.),
        limit,
        order("XRP", "conditional", "sell", 1., false),
    ] {
        let locks = unconfirmed(100., vec![earlier]);
        assert_eq!(
            ask(&locks, vec![close("XRP", 5.)], &five).0,
            Beside::EarlierClose
        );
        assert_eq!(
            ask(&locks, vec![stop("XRP", 8.)], &five),
            (Beside::Closes, vec![5.])
        );
    }
    // a stop without an answer closes nothing yet
    let locks = unconfirmed(100., vec![stop("XRP", 5.)]);
    assert_eq!(ask(&locks, vec![close("XRP", 5.)], &five).0, Beside::Closes);
    // one an earlier engine left may be anything
    let mut locks = OrderLocks::fencing_placements(true);
    locks.clock = 100.;
    for symbol in [Some(&["XRP".to_owned()][..]), None] {
        locks.fence(symbol);
        assert_eq!(
            ask(&locks, vec![close("XRP", 5.)], &five).0,
            Beside::EarlierClose
        );
        assert_eq!(ask(&locks, vec![stop("XRP", 5.)], &five).0, Beside::Closes);
    }
}

#[test]
fn what_is_unconfirmed_adds_up_until_a_read_ends_it() {
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    let mut locks = unconfirmed(100., vec![close("XRP", 1.)]);
    let opens = place(2, vec![order("XRP", "market", "buy", 1., false)]);
    let passes = Admission {
        only_closes: true,
        ..Admission::default()
    };
    locks.admit_unscoped(&opens, &store(), passes).unwrap();
    locks.settle_mark(2, true);
    assert_eq!(
        ask(&locks, vec![close("XRP", 5.)], &five).0,
        Beside::EarlierClose
    );
}

#[test]
fn an_order_sent_or_answered_after_the_read_was_asked_for_ends_what_it_says() {
    let five = read(900., &[("XRP", "long", 5.)], &[]);
    let passes = Admission {
        only_closes: true,
        ..Admission::default()
    };
    let mut locks = opening("XRP");
    locks.clock = 950.;
    (locks.admit_unscoped(&place(2, vec![close("XRP", 5.)]), &store(), passes)).unwrap();
    assert_eq!(ask(&locks, vec![close("XRP", 5.)], &five).0, Beside::Fenced);
    // in flight, a newer read does not say whether it will still close something
    let newer = read(960., &[("XRP", "long", 5.)], &[]);
    assert_eq!(
        ask(&locks, vec![close("XRP", 5.)], &newer).0,
        Beside::EarlierClose
    );
    locks.clock = 970.;
    locks.settle_mark(2, false);
    assert_eq!(
        ask(&locks, vec![close("XRP", 5.)], &newer).0,
        Beside::Fenced
    );
    let newest = read(970., &[("XRP", "long", 1.)], &[]);
    assert_eq!(
        ask(&locks, vec![close("XRP", 5.)], &newest),
        (Beside::Closes, vec![1.])
    );
}

#[test]
fn an_inverse_close_is_sized_by_what_the_position_is_worth() {
    // 0.01 coins are worth ten contracts of 100 dollars here, not a fraction of one
    let coins = read(900., &[("INV", "long", 0.01)], &[]);
    assert_eq!(
        ask(&opening("INV"), vec![close("INV", 10.)], &coins),
        (Beside::Fenced, vec![10.]),
        "an older engine does not say what it is worth"
    );
    let row = r#"{"symbol":"INV","side":"long","contracts":0.01,"notional":1000}"#;
    let body = format!(r#"{{"skipped":[],"open":[{row}]}}"#);
    let worth = PositionsRead::parse(900., &body).unwrap();
    for (asked, sent) in [(12., 10.), (10., 10.), (4., 4.)] {
        assert_eq!(
            ask(&opening("INV"), vec![close("INV", asked)], &worth),
            (Beside::Closes, vec![sent])
        );
    }
}

#[test]
fn what_is_only_listed_lets_out_a_first_stop_alone() {
    let mut store = store();
    store.set_positions(vec![position(MarginType::Cross)]);
    let listed = PositionsRead::for_first_stop(&store, 900., opening("XRP").writes);
    let locks = opening("XRP");
    let say = |store: &Store, order: PlaceOrderOpts| {
        let mut command = place(9, vec![order]);
        let mut reads = Reads {
            last: Some(listed.clone()),
            ..Reads::default()
        };
        let said = beside(store, &locks, &mut command, &mut reads, 1_000.);
        let Command::PlaceOrders { orders, .. } = command else {
            unreachable!()
        };
        (said, orders[0].amount)
    };
    assert_eq!(
        say(&store, stop("XRP", 8.)),
        (Beside::Closes, 8.),
        "never cut"
    );
    assert_eq!(say(&store, close("XRP", 5.)).0, Beside::Fenced);
    let take_profit = order("XRP", "take_profit_market", "sell", 5., true);
    assert_eq!(say(&store, take_profit).0, Beside::Fenced);
    store.set_orders(vec![resting_stop()]);
    assert_eq!(say(&store, stop("XRP", 5.)).0, Beside::Fenced, "it has one");
}

/// The trader was told what can go wrong and sends it all the same: that one command, and no other.
#[test]
fn one_close_is_sent_anyway_with_the_size_listed() {
    let mut store = store();
    store.set_positions(vec![position(MarginType::Cross)]);
    // the unconfirmed order may be a close itself
    let locks = unconfirmed(100., vec![close("XRP", 5.)]);
    let mut reads = Reads::default();
    let say = |reads: &mut Reads, id, order: PlaceOrderOpts| {
        let mut command = place(id, vec![order]);
        let said = beside(&store, &locks, &mut command, reads, 1_000.);
        let Command::PlaceOrders { orders, .. } = command else {
            unreachable!()
        };
        (said, orders[0].amount)
    };
    reads.anyway = Some(9);
    // a second press on the same coin at the same moment is not the one that was approved
    assert_eq!(say(&mut reads, 8, close("XRP", 8.)).0, Beside::Fenced);
    assert_eq!(say(&mut reads, 9, close("XRP", 8.)), (Beside::Closes, 5.));
    assert_eq!(
        say(&mut reads, 9, close("XRP", 8.)).0,
        Beside::Fenced,
        "once"
    );
    reads.anyway = Some(9);
    let opens = order("XRP", "market", "sell", 1., false);
    assert_eq!(say(&mut reads, 9, opens).0, Beside::Fenced);
}

/// It does not end what a read just said for another close.
#[test]
fn a_close_sent_anyway_leaves_the_last_read_in_place() {
    let locks = opening("XRP");
    let mut reads = Reads {
        last: Some(read(900., &[("XRP", "long", 5.)], &[])),
        anyway: Some(8),
        ..Default::default()
    };
    let mut anyway = place(8, vec![close("TEN", 1.)]);
    beside(&store(), &opening("TEN"), &mut anyway, &mut reads, 1_000.);
    let mut command = place(9, vec![close("XRP", 5.)]);
    assert_eq!(
        beside(&store(), &locks, &mut command, &mut reads, 1_000.),
        Beside::Closes
    );
}

#[test]
fn a_close_says_when_it_was_cut_and_when_its_position_may_grow() {
    let say = |locks: &OrderLocks, order: PlaceOrderOpts, read: &PositionsRead| {
        let mut command = place(9, vec![order]);
        let mut reads = Reads {
            last: Some(read.clone()),
            ..Reads::default()
        };
        beside(&store(), locks, &mut command, &mut reads, 1_000.);
        let told = reads.told.pop();
        told.map(|told| {
            (
                told.reduced.map(|(asked, sent, _)| (asked, sent)),
                told.may_grow,
            )
        })
    };
    let thirty = read(900., &[("TEN", "long", 30.)], &[]);
    // in coins, not in contracts of ten
    let cut = Some((Some((90., 30.)), true));
    assert_eq!(say(&opening("TEN"), close("TEN", 9.), &thirty), cut);
    assert_eq!(
        say(&opening("TEN"), close("TEN", 3.), &thirty),
        Some((None, true))
    );
    let stops = unconfirmed(100., vec![stop("TEN", 3.)]);
    assert_eq!(say(&stops, close("TEN", 3.), &thirty), None);
}

fn resting_stop() -> crate::model::Order {
    crate::model::Order {
        id: "1".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "XRP".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 1.,
        amount: 5.,
        filled: 0.,
        remaining: 5.,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

#[test]
fn an_order_that_can_open_and_a_spot_sell_stay_fenced() {
    let locks = opening("XRP");
    let five = read(900., &[("XRP", "long", 5.), ("SPOT", "long", 5.)], &[]);
    let opens = order("XRP", "market", "sell", 1., false);
    assert_eq!(ask(&locks, vec![opens.clone()], &five).0, Beside::Fenced);
    assert_eq!(
        ask(&locks, vec![close("XRP", 1.), opens], &five).0,
        Beside::Fenced
    );
    assert_eq!(
        ask(&opening("SPOT"), vec![close("SPOT", 1.)], &five).0,
        Beside::Fenced
    );
    assert_eq!(
        ask(&locks, vec![close("UNLISTED", 1.), close("XRP", 1.)], &five).0,
        Beside::Fenced
    );
    // nothing is unconfirmed on it: no size is touched
    assert_eq!(
        ask(&locks, vec![close("TEN", 9.)], &five),
        (Beside::Fenced, vec![9.])
    );
}

#[test]
fn a_spot_sell_goes_out_beside_a_buy_and_never_beside_what_may_be_a_sell() {
    let sell = || order("SPOT", "market", "sell", 9., false);
    let say = |locks: &OrderLocks, orders: Vec<PlaceOrderOpts>, anyway: Option<CommandId>| {
        let mut reads = Reads {
            anyway,
            ..Reads::default()
        };
        let said = spot_sells(&store(), locks, &place(9, orders), &mut reads);
        assert_ne!(reads.anyway, Some(9), "used up");
        said
    };
    let buy = opening("SPOT");
    assert_eq!(say(&buy, vec![sell()], None), Some(Beside::Closes));
    let mut with_stop = order("SPOT", "limit", "buy", 1., false);
    with_stop.stop_loss = Some(0.5);
    // a stop without an answer may have been triggered already
    let waits = order("SPOT", "stop_market", "sell", 1., false);
    for earlier in [
        sell(),
        order("SPOT", "limit", "sell", 1., false),
        waits,
        with_stop,
    ] {
        let locks = unconfirmed(100., vec![earlier]);
        assert_eq!(say(&locks, vec![sell()], None), Some(Beside::EarlierClose));
        assert_eq!(
            say(&locks, vec![sell()], Some(8)),
            Some(Beside::EarlierClose)
        );
        assert_eq!(say(&locks, vec![sell()], Some(9)), Some(Beside::Closes));
    }
    // an order an earlier engine left may be anything
    let mut anything = OrderLocks::fencing_placements(true);
    anything.fence(None);
    assert_eq!(
        say(&anything, vec![sell()], None),
        Some(Beside::EarlierClose)
    );
    // not a Spot sell
    assert_eq!(
        say(&buy, vec![order("SPOT", "market", "buy", 1., false)], None),
        None
    );
    assert_eq!(say(&buy, vec![sell(), close("XRP", 1.)], None), None);
    assert_eq!(
        say(&opening("XRP"), vec![sell()], None),
        None,
        "nothing holds it"
    );
}

fn listed_as(mode: Option<MarginType>) -> Store {
    let mut store = store();
    if let Some(mode) = mode {
        store.set_positions(vec![crate::model::Position {
            id: "p".into(),
            symbol: "XRP".into(),
            side: PositionSide::Long,
            entry_price: 1.,
            notional: 5.,
            leverage: 1.,
            margin_type: Some(mode),
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts: 5.,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        }]);
    }
    store
}

fn found(asked_at: f64, mode: &str) -> Option<PositionsRead> {
    let row = r#"{"symbol":"XRP","side":"long","contracts":5,"marginType":"MODE"}"#;
    let body = format!(r#"{{"skipped":[],"open":[{}]}}"#, row.replace("MODE", mode));
    PositionsRead::parse(asked_at, &body)
}

/// One close went out on a read, and a second is pressed while that read is still fresh but older
/// than the write: it is meant for what is listed at its press too.
#[test]
fn a_close_pressed_on_a_used_read_keeps_the_position_it_was_meant_for() {
    let cross = listed_as(Some(MarginType::Cross));
    for (mode, said) in [("isolated", Beside::Fenced), ("cross", Beside::Closes)] {
        let mut locks = opening("XRP");
        let mut reads = Reads::default();
        let mut first = place(8, vec![stop("XRP", 5.)]);
        let press = |command: &mut Command, locks: &OrderLocks, reads: &mut Reads, now| {
            beside(&cross, locks, command, reads, now)
        };
        assert_eq!(
            press(&mut first, &locks, &mut reads, 1_000.),
            Beside::Fenced
        );
        reads.last = found(1_000., "cross");
        assert_eq!(
            press(&mut first, &locks, &mut reads, 1_100.),
            Beside::Closes
        );
        // the first one's write ended after the read was asked for
        locks.clock = 1_200.;
        (locks.admit_unscoped(
            &first,
            &cross,
            Admission {
                only_closes: true,
                ..Default::default()
            },
        ))
        .unwrap();
        locks.settle_mark(8, false);

        let mut second = place(9, vec![stop("XRP", 5.)]);
        assert_eq!(
            press(&mut second, &locks, &mut reads, 1_300.),
            Beside::Fenced
        );
        reads.last = found(1_400., mode);
        assert_eq!(
            press(&mut second, &locks, &mut reads, 1_500.),
            said,
            "{mode}"
        );
    }
}

/// A read was there already when the close was pressed, so it was never held.
#[test]
fn a_first_press_is_compared_with_what_is_listed_too() {
    let locks = opening("XRP");
    for (mode, said) in [("isolated", Beside::Fenced), ("cross", Beside::Closes)] {
        let mut reads = Reads {
            last: found(900., mode),
            ..Default::default()
        };
        let mut command = place(9, vec![close("XRP", 5.)]);
        let cross = listed_as(Some(MarginType::Cross));
        assert_eq!(
            beside(&cross, &locks, &mut command, &mut reads, 1_000.),
            said,
            "{mode}"
        );
    }
}

/// Where cross and isolated can be open at once, a close pressed while no position was listed
/// could mean either.
#[test]
fn a_close_pressed_before_its_position_was_listed_is_refused_where_two_can_be_open() {
    let locks = opening("XRP");
    let limit = || order("XRP", "limit", "sell", 5., true);
    for (both, sent, said) in [
        (true, close("XRP", 5.), Beside::NotListed),
        (true, limit(), Beside::NotListed),
        (true, stop("XRP", 5.), Beside::Closes),
        (false, close("XRP", 5.), Beside::Closes),
        (false, limit(), Beside::Closes),
    ] {
        let (unlisted, cross) = (listed_as(None), listed_as(Some(MarginType::Cross)));
        let mut reads = Reads {
            both_modes: both,
            ..Default::default()
        };
        let press = |store: &Store, reads: &mut Reads, now| {
            beside(store, &locks, &mut place(9, vec![sent.clone()]), reads, now)
        };
        assert_eq!(press(&unlisted, &mut reads, 1_000.), Beside::Fenced);
        reads.last = found(1_100., "cross");
        // listed by the time the host sends it again: it was still pressed before that
        assert_eq!(press(&cross, &mut reads, 1_200.), said);
        // pressed again after the resend, it is meant for the one listed now
        if said == Beside::NotListed {
            reads.last = found(3_500., "cross");
            assert_eq!(press(&cross, &mut reads, 3_501.), Beside::Closes);
        }
        // a read that was there at the press: refused, and so is the one resend
        let mut reads = Reads {
            last: found(1_100., "cross"),
            both_modes: both,
            ..Default::default()
        };
        assert_eq!(press(&unlisted, &mut reads, 1_200.), said);
        if said == Beside::NotListed {
            // two that wait together are both refused
            assert_eq!(press(&cross, &mut reads, 1_300.), said);
            assert_eq!(press(&cross, &mut reads, 1_400.), said);
        }
    }
}

/// Two closes of one command share a side; the first must not end what the second is held by.
#[test]
fn two_closes_of_one_command_pressed_too_early_are_both_refused_again() {
    let locks = opening("XRP");
    let mut reads = Reads {
        last: found(900., "cross"),
        both_modes: true,
        ..Default::default()
    };
    let mut press = |store: &Store, now| {
        let mut both = place(9, vec![close("XRP", 2.), close("XRP", 3.)]);
        beside(store, &locks, &mut both, &mut reads, now)
    };
    assert_eq!(press(&listed_as(None), 1_000.), Beside::NotListed);
    let cross = listed_as(Some(MarginType::Cross));
    assert_eq!(press(&cross, 1_100.), Beside::NotListed);
}

/// A page's clock may stand still between a write's end and the next event.
#[test]
fn a_read_asked_for_before_a_write_ended_is_old_on_a_clock_that_stands_still() {
    let say = |asked_first: bool| {
        let mut locks = opening("XRP");
        let mut reads = Reads::default();
        locks.clock = 1_000.;
        if asked_first {
            reads.asking(1_000., locks.writes);
        }
        let passes = Admission {
            only_closes: true,
            ..Default::default()
        };
        let first = place(2, vec![stop("XRP", 5.)]);
        (locks.admit_unscoped(&first, &store(), passes)).unwrap();
        locks.settle_mark(2, false);
        if !asked_first {
            reads.asking(1_000., locks.writes);
        }
        reads.answered(1_000., Some(read(1_000., &[("XRP", "long", 5.)], &[])));
        let mut command = place(9, vec![close("XRP", 5.)]);
        beside(&store(), &locks, &mut command, &mut reads, 1_000.)
    };
    assert_eq!(say(true), Beside::Fenced);
    assert_eq!(say(false), Beside::Closes);
}
