use super::*;
use crate::model::{Balance, CurrencyBalance, PositionSide};
use crate::whole_stop::tests::{market, order, stop, store as held};

/// A long of 30 coins, one coin to a contract, in a position list that is loaded.
fn long() -> Store {
    shown(&[(PositionSide::Long, 30.)])
}

fn shown(positions: &[(PositionSide, f64)]) -> Store {
    let mut store = held(None, positions);
    store.set_loaded(|loaded| loaded.positions = true);
    store
}

fn places(orders: Vec<PlaceOrderOpts>, enforced: bool) -> Work {
    let command = Command::PlaceOrders { command: 1, orders };
    Work::of(&command, &Store::default(), &|_| enforced)
}

fn close(amount: f64) -> Work {
    places(vec![market("sell", amount, true)], false)
}

fn cancel(id: &str, symbol: &str) -> Work {
    let command = Command::CancelOrdersWithSymbols {
        command: 1,
        orders: vec![crate::model::CancelOrderRef {
            id: id.into(),
            symbol: symbol.into(),
        }],
        own_orders: false,
    };
    Work::of(&command, &Store::default(), &|_| false)
}

fn cancel_all(symbol: &str) -> Work {
    let command = Command::CancelSymbolOrders {
        command: 1,
        symbol: symbol.into(),
    };
    Work::of(&command, &Store::default(), &|_| false)
}

fn leverage(symbol: &str) -> Work {
    let command = Command::SetLeverage {
        command: 1,
        symbol: symbol.into(),
        leverage: 5.,
        side: None,
    };
    Work::of(&command, &Store::default(), &|_| false)
}

fn opening() -> Work {
    places(
        vec![order(
            r#"{"symbol":"XRPUSDT","type":"limit","side":"buy","amount":5,"price":1,"clientOrderId":"opening"}"#,
        )],
        false,
    )
}

fn elsewhere(json: &str) -> Work {
    places(vec![order(json)], false)
}

fn passes(work: &Work, other: &Work, store: &Store) -> bool {
    work.may_pass([other].into_iter(), store, true)
}

#[test]
fn closes_stops_and_cancels_pass_an_unanswered_opening_and_openings_do_not() {
    let store = long();
    for work in [
        close(30.),
        places(vec![stop(30.)], false),
        cancel("other", "XRPUSDT"),
        cancel("other", "ETHUSDT"),
    ] {
        assert!(passes(&work, &opening(), &store), "{work:?}");
    }
    for work in [
        opening(),
        elsewhere(r#"{"symbol":"ETHUSDT","type":"market","side":"buy","amount":1}"#),
        places(
            vec![market("sell", 1., true), market("sell", 1., false)],
            false,
        ),
        leverage("ETHUSDT"),
    ] {
        assert!(!passes(&work, &opening(), &store), "{work:?}");
        assert!(work.may_pass(std::iter::empty(), &store, true));
    }
}

#[test]
fn a_close_in_another_market_needs_no_position_shown() {
    let work = elsewhere(
        r#"{"symbol":"ETHUSDT","type":"market","side":"sell","amount":9,"reduceOnly":true}"#,
    );
    assert!(passes(&work, &opening(), &Store::default()));
}

#[test]
fn nothing_passes_a_write_about_the_same_order() {
    let store = long();
    assert!(!passes(&cancel("opening", "XRPUSDT"), &opening(), &store));
    let mut leg = cancel("leg", "XRPUSDT");
    leg.names("opening");
    assert!(!passes(&leg, &opening(), &store));
}

#[test]
fn a_close_passes_only_for_a_position_that_is_shown_and_large_enough() {
    let other = opening();
    assert!(!passes(&close(31.), &other, &long()));
    assert!(!passes(&close(1.), &other, &shown(&[])));
    assert!(!passes(
        &close(1.),
        &other,
        &shown(&[(PositionSide::Short, 30.)])
    ));
    // The same position in a list that is not loaded yet.
    let mut loading = long();
    loading.set_loaded(|loaded| loaded.positions = false);
    assert!(!passes(&close(1.), &other, &loading));
    // A stop above the position could open the other side, unless the exchange clips it.
    assert!(!passes(&places(vec![stop(60.)], false), &other, &long()));
    assert!(passes(&places(vec![stop(60.)], true), &other, &long()));
    let whole = places(vec![stop(0.)], false);
    assert!(passes(&whole, &other, &long()));
    assert!(!passes(&whole, &other, &shown(&[])));
}

#[test]
fn closes_on_their_way_count_against_the_position() {
    let limit = |amount: f64| {
        elsewhere(&format!(
            r#"{{"symbol":"XRPUSDT","type":"limit","side":"sell","amount":{amount},"price":2,"reduceOnly":true}}"#
        ))
    };
    let store = long();
    let both = [opening(), close(20.)];
    assert!(limit(10.).may_pass(both.iter(), &store, true));
    assert!(!limit(11.).may_pass(both.iter(), &store, true));
    // Two orders of one command count together.
    let pair = |second: f64| {
        let mut orders = vec![market("sell", 20., true)];
        orders.push(order(&format!(
            r#"{{"symbol":"XRPUSDT","type":"limit","side":"sell","amount":{second},"price":2,"reduceOnly":true}}"#
        )));
        places(orders, false)
    };
    assert!(passes(&pair(10.), &opening(), &store));
    assert!(!passes(&pair(11.), &opening(), &store));
    // A stop waits for its price, so it takes nothing from a close.
    assert!(passes(&close(30.), &places(vec![stop(30.)], false), &store));
    // With everything already closing, a stop for what is left has nothing to protect.
    assert!(!passes(&places(vec![stop(0.)], false), &close(30.), &store));
}

#[test]
fn a_second_order_like_the_unanswered_one_waits() {
    let store = long();
    assert!(!passes(&close(5.), &close(5.), &store));
    let stops = || places(vec![stop(5.)], true);
    assert!(!passes(&stops(), &stops(), &store));
    let selling = places(vec![market("sell", 5., false)], false);
    assert!(!passes(&close(5.), &selling, &store));
}

#[test]
fn in_hedge_mode_an_opening_on_the_same_side_is_for_the_other_position() {
    let mut store = shown(&[(PositionSide::Long, 30.), (PositionSide::Short, 10.)]);
    store.set_hedged(true);
    let selling = places(vec![market("sell", 5., false)], false);
    assert!(passes(&close(30.), &selling, &store));
    assert!(!passes(&close(31.), &selling, &store));
}

#[test]
fn a_cancel_in_the_same_market_passes_only_where_the_exchange_allows_it() {
    let cancel = cancel("other", "XRPUSDT");
    assert!(!cancel.may_pass([&opening()].into_iter(), &long(), false));
    assert!(cancel.may_pass([&leverage("ETHUSDT")].into_iter(), &long(), false));
}

#[test]
fn a_cancel_of_everything_waits_for_what_is_still_to_be_sent() {
    let mut other = opening();
    assert!(!passes(&cancel_all("XRPUSDT"), &other, &long()));
    assert!(passes(&cancel_all("ETHUSDT"), &other, &long()));
    other.more = false;
    assert!(passes(&cancel_all("XRPUSDT"), &other, &long()));
}

#[test]
fn an_order_that_rests_never_passes_a_cancel_of_everything() {
    let all = cancel_all("XRPUSDT");
    assert!(!passes(&places(vec![stop(30.)], false), &all, &long()));
    assert!(passes(&close(30.), &all, &long()));
}

#[test]
fn nothing_joins_a_write_that_holds_its_markets() {
    let mode = Work::of(
        &Command::SetPositionMode {
            command: 1,
            hedged: true,
            symbol: None,
        },
        &Store::default(),
        &|_| false,
    );
    for work in [close(1.), cancel("other", "XRPUSDT")] {
        assert!(!passes(&work, &mode, &long()));
    }
}

#[test]
fn a_moved_stop_passes_only_writes_about_other_markets() {
    let moved = |symbol: &str| {
        elsewhere(&format!(
            r#"{{"symbol":"{symbol}","type":"stop_market","side":"sell","amount":5,"price":0.9,"reduceOnly":true,"replacesOrderId":"old"}}"#
        ))
    };
    assert_eq!(moved("XRPUSDT").kind, Kind::Moves);
    assert!(!passes(&moved("XRPUSDT"), &opening(), &long()));
    assert!(passes(&moved("ETHUSDT"), &opening(), &long()));
}

#[test]
fn a_close_goes_first_and_has_the_last_free_place() {
    let store = long();
    let (one, two, three) = (opening(), cancel("a", "ETHUSDT"), cancel("b", "ETHUSDT"));
    let (shut, other) = (close(1.), cancel("c", "ETHUSDT"));
    let next = |under_way: &[&Work], queue: &[&Work]| next(under_way, queue, &store, true);
    assert_eq!(next(&[&one], &[&other, &shut]), Some(1));
    assert_eq!(next(&[&one], &[&other]), Some(0));
    assert_eq!(next(&[&one, &two, &three], &[&other, &shut]), Some(1));
    assert_eq!(next(&[&one, &two, &three], &[&other]), None);
    assert_eq!(next(&[&one, &two, &three, &other], &[&shut]), None);
    assert_eq!(next(&[&one], &[&opening()]), None);
    assert_eq!(next(&[], &[&opening()]), Some(0));
}

/// A Spot account that shows 30 coins.
fn holding() -> Store {
    let mut store = Store::default();
    let mut markets = held(None, &[]).markets().to_vec();
    markets[0].is_spot = Some(true);
    store.set_markets(markets);
    store.set_currency_balances(vec![CurrencyBalance {
        currency: "XRP".into(),
        balance: Balance {
            total: 30.,
            ..Balance::default()
        },
    }]);
    store
}

#[test]
fn a_spot_sell_at_market_or_as_a_stop_closes_what_is_held() {
    let store = holding();
    let asks = |order| {
        let command = Command::PlaceOrders {
            command: 1,
            orders: vec![order],
        };
        Work::of(&command, &store, &|_| false)
    };
    let buy = asks(market("buy", 5., false));
    for order in [
        market("sell", 30., false),
        market("sell", 30., true),
        stop(30.),
    ] {
        let work = asks(order);
        assert_eq!(work.kind, Kind::Closes);
        assert!(passes(&work, &buy, &store), "{work:?}");
        assert!(!passes(&work, &buy, &Store::default()), "{work:?}");
    }
    assert!(!passes(&asks(market("sell", 31., false)), &buy, &store));
    let limit = r#"{"symbol":"XRPUSDT","type":"limit","side":"sell","amount":5,"price":2}"#;
    for opens in [market("buy", 5., false), order(limit)] {
        assert_eq!(asks(opens).kind, Kind::Ordinary);
    }
}
