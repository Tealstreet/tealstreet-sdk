//! Ports of the TEAL-1135 cases in `autoStopCoinBalanceRow.test.ts`, on the real core and through whole rounds:
//! a long of 6,000 contracts of $1 from 60,000, margined in BTC. 0.005 BTC is lost at 57,143, 0.002 at 58,824,
//! $100 at 59,000, and $100 read as 100 BTC near 15,000.

use std::rc::Rc;

use serde_json::{Value, json};

use super::closed_trade::TradesView;
use super::fixtures::*;
use super::flat_side_tests::{Scene, percent};
use super::maintainer::{CorePricing, Event, plan_side};
use super::messages;
use super::state::AutoStopState;
use crate::settings::MaxLoss;
use crate::types::{Leg, Market, Order, PositionSide};

/// 1% of 0.5 BTC.
const CURRENT: f64 = 57_143.0;

fn fixed() -> MaxLoss {
    MaxLoss::Amount { value: 100.0 }
}

struct Coin {
    scene: Scene,
    warned: Vec<String>,
}

impl Coin {
    /// The long with no stop yet, and the coin's own balance row of 0.5 BTC.
    fn hold(max_loss: MaxLoss) -> Self {
        let mut scene = Scene::new();
        scene.orders = vec![];
        scene.positions = vec![long(0.1)];
        scene.market = Market {
            quote: "USD".into(),
            is_inverse: Some(true),
            precision: crate::types::Precision {
                amount: 1.0,
                price: 0.1,
            },
            ..market()
        };
        scene.max_loss = max_loss.clone();
        scene.state.mode.max_loss = max_loss;
        let mut coin = Coin {
            scene,
            warned: vec![],
        };
        coin.with_row(0.5);
        coin
    }

    fn with_row(&mut self, held: f64) {
        self.scene.balance = held;
        self.scene.balance_in_quote = false;
    }

    /// The venue lists other currencies and not the coin, so the host reads no number.
    fn no_row(&mut self) {
        self.scene.balance = f64::NAN;
        self.scene.balance_in_quote = true;
    }

    /// As a settings delivery brings it.
    fn save(&mut self, value: f64, currency: Option<&str>) {
        let mut record = json!({ "value": value, "from": self.scene.max_loss });
        if let Some(currency) = currency {
            record["currency"] = json!(currency);
        }
        let frozen = json!({ ACCOUNT: { SYMBOL: { "long": record } } });
        self.scene.state.set_frozen_max_loss(&frozen);
    }

    fn record(&self) -> &Value {
        &self.scene.state.frozen()[ACCOUNT][SYMBOL]["long"]
    }

    fn rest(&mut self, price: f64) {
        self.scene.orders = vec![Rc::new(stop("own", price))];
    }

    fn frame(&mut self) -> Vec<f64> {
        let now = self.scene.now;
        self.scene.view(|scene, view| {
            let trades = TradesView {
                positions: view.positions,
                positions_loaded: view.positions_loaded,
                positions_complete: view.positions_complete,
                positions_stale: view.positions_stale,
                balance_loaded: view.balance_loaded,
                live: true,
                positions_requested_at: None,
                positions_undated: 0,
                has_market: &|_| true,
            };
            scene
                .state
                .follow_closed_trades(ACCOUNT, None, &trades, now);
        });
        let moves = self.scene.round_now();
        for event in self.scene.maintainer.take_events() {
            match event {
                Event::Warn { message, .. } => self.warned.push(message.text),
                Event::ClearWarning { .. } => self.warned.push(String::new()),
                _ => {}
            }
        }
        self.scene.now += 60_000.0;
        moves
    }

    /// The prices placed and moved to, over a few rounds.
    fn settle(&mut self) -> (Vec<f64>, Vec<f64>) {
        self.scene.placed.clear();
        let moved = (0..3).flat_map(|_| self.frame()).collect();
        (self.scene.placed.clone(), moved)
    }

    /// The first stop placed with none resting; it then rests.
    fn placed(&mut self) -> Option<f64> {
        self.scene.placed.clear();
        for _ in 0..3 {
            self.frame();
            if let Some(price) = self.scene.placed.first().copied() {
                self.rest(price);
                return Some(price);
            }
        }
        None
    }

    fn last_written(&self) -> Option<f64> {
        let state = &self.scene.state;
        state.last_own_stop_price(ACCOUNT, SYMBOL, PositionSide::Long)
    }

    fn says(&self, message: &messages::RuntimeMessage) -> bool {
        self.warned
            .last()
            .is_some_and(|said| said.contains(&message.text))
    }
}

/// The core allows for the buffer, so its price is a little nearer than the plain figure.
#[track_caller]
fn near(price: Option<f64>, expected: f64) {
    let price = price.expect("a price");
    assert!(
        (-1.0..80.0).contains(&(price - expected)),
        "{price}, not {expected}"
    );
}

// TS: "saves the currency with the number: $_name"
#[test]
fn saves_the_currency_with_the_number() {
    for (in_dollars, currency) in [(false, "BTC"), (true, "USD")] {
        let mut coin = Coin::hold(percent(1.0));
        if in_dollars {
            (coin.scene.balance, coin.scene.balance_in_quote) = (10_000.0, true);
        }
        coin.frame();
        assert_eq!(coin.record()["currency"], currency);
    }
}

// TS: "never reads saved dollars as the coin once its row arrives: $kind"
#[test]
fn never_reads_saved_dollars_as_the_coin() {
    for (max_loss, at) in [(percent(1.0), CURRENT), (fixed(), 59_000.0)] {
        let mut coin = Coin::hold(max_loss);
        coin.save(100.0, Some("USD"));
        near(coin.placed(), at);
        assert_eq!(coin.record()["value"], 100.0, "kept");
    }
}

// TS: "waits, with the notice, on saved coins while the coin's row is missing, then uses them"
#[test]
fn waits_on_saved_coins_while_the_row_is_missing_then_uses_them() {
    let mut coin = Coin::hold(percent(1.0));
    coin.save(0.002, Some("BTC"));
    coin.no_row();
    assert_eq!(coin.settle(), (vec![], vec![]));
    assert_eq!(coin.record()["value"], 0.002);
    coin.with_row(0.5);
    near(coin.placed(), 58_824.0);
}

// Rust only: dollars of any name are one money
#[test]
fn dollar_currencies_read_as_one_another() {
    for currency in ["USDT", "USDC", "USD"] {
        let mut coin = Coin::hold(percent(1.0));
        (coin.scene.balance, coin.scene.balance_in_quote) = (20_000.0, true);
        coin.save(100.0, Some(currency));
        near(coin.placed(), 59_000.0);
    }
}

// TS: "stops at $_name, and keeps the record"
#[test]
fn an_unlabelled_record_takes_the_nearer_of_the_two_stops() {
    for (value, at) in [(100.0, CURRENT), (0.002, 58_824.0), (1e-9, CURRENT)] {
        let mut coin = Coin::hold(percent(1.0));
        coin.scene.last = 59_500.0;
        coin.save(value, None);
        near(coin.placed(), at);
        assert_eq!(coin.record()["value"], value);
        assert_eq!(coin.record().get("currency"), None);
    }
}

/// 0.00033 BTC is lost already, so 1% of `held` may have no stop.
fn past(value: f64, held: f64) -> Coin {
    let mut coin = Coin::hold(percent(1.0));
    coin.scene.last = 59_800.0;
    coin.save(value, None);
    coin.with_row(held);
    coin
}

// TS: "never moves a resting stop farther to the saved one: %s BTC"
#[test]
fn a_saved_number_alone_never_moves_a_resting_stop_farther() {
    for held in [1e-9, 0.01] {
        let mut coin = past(100.0, held);
        coin.rest(59_000.0);
        assert_eq!(coin.settle(), (vec![], vec![]), "{held}");
        assert!(coin.says(&messages::auto_no_stop()), "{:?}", coin.warned);
    }
}

// TS: "still brings a farther stop nearer, to the saved one"
#[test]
fn a_saved_number_alone_brings_a_farther_stop_nearer() {
    let mut coin = past(0.002, 1e-9);
    coin.rest(50_000.0);
    let (placed, moved) = coin.settle();
    assert!(placed.is_empty() && moved.len() == 1, "{moved:?}");
    near(moved.first().copied(), 58_824.0);
}

// TS: "never moves a resting entry's own stop farther either"
#[test]
fn a_saved_number_alone_never_moves_an_entrys_own_stop_farther() {
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    let sized = |order: Order| Order {
        amount: 100.0,
        remaining: 100.0,
        ..order
    };
    let own = entry("e1", Some("tsasl1234567890123456"));
    coin.scene.orders.extend([
        Rc::new(Order {
            price: 59_700.0,
            ..sized(own)
        }),
        Rc::new(sized(leg("e1__stop_loss", "e1", 59_100.0))),
    ]);
    assert_eq!(coin.settle(), (vec![], vec![]));
}

// TS: "places the saved one where no stop rests, and still says none fits"
#[test]
fn a_saved_number_alone_is_placed_where_no_stop_rests() {
    let mut coin = past(0.002, 1e-9);
    near(coin.placed(), 58_824.0);
    coin.frame();
    assert!(coin.says(&messages::auto_no_stop()), "{:?}", coin.warned);
}

// TS: "refuses an add, which the saved one alone would admit", by the plan the gate asks for
#[test]
fn no_opening_is_admitted_on_the_saved_number_alone() {
    let opens = |held: f64| {
        let mut coin = past(100.0, held);
        coin.rest(59_000.0);
        let leg = Leg {
            price: 60_000.0,
            native_size: 100.0,
            market_filled: true,
            trigger: None,
        };
        let now = coin.scene.now;
        coin.scene.view(|scene, view| {
            let (state, legs) = (&mut scene.state, Some(std::slice::from_ref(&leg)));
            let side = PositionSide::Long;
            plan_side(&CorePricing, state, ACCOUNT, &view, SYMBOL, side, legs, now)
                .unwrap()
                .price()
                .is_some()
        })
    };
    assert!(!opens(0.01));
    assert!(opens(1.0), "the current max loss has room for it");
}

// TS: "a percentage waits, with the notice; resting stop: %s", and with a number that would move it
#[test]
fn a_percentage_waits_while_the_coin_has_no_row() {
    for (value, resting) in [
        (0.002, None),
        (0.002, Some(50_000.0)),
        (0.002, Some(59_500.0)),
        (20.0, Some(50_000.0)),
    ] {
        let mut coin = Coin::hold(percent(1.0));
        coin.scene.last = 61_000.0;
        coin.save(value, None);
        coin.no_row();
        if let Some(price) = resting {
            coin.rest(price);
        }
        assert_eq!(coin.settle(), (vec![], vec![]), "{value} {resting:?}");
        assert_eq!(coin.record()["value"], value);
        coin.with_row(0.5);
        if resting == Some(50_000.0) && value == 0.002 {
            near(coin.settle().1.first().copied(), 58_824.0);
        }
    }
}

// TS: "a fixed one $_name"
#[test]
fn a_fixed_max_loss_prices_the_side_itself_while_the_coin_has_no_row() {
    for (resting, placed, moved) in [
        (None, Some(59_000.0), None),
        (Some(50_000.0), None, Some(59_000.0)),
        (Some(59_500.0), None, None),
    ] {
        let mut coin = Coin::hold(fixed());
        coin.scene.last = 61_000.0;
        coin.save(0.002, None);
        coin.no_row();
        match resting {
            Some(price) => {
                coin.rest(price);
                let (sent, moves) = coin.settle();
                assert!(sent.is_empty(), "{sent:?}");
                match moved {
                    Some(at) => near(moves.first().copied(), at),
                    None => assert!(moves.is_empty(), "{moves:?}"),
                }
            }
            None => near(coin.placed(), placed.unwrap()),
        }
        assert_eq!(coin.record()["value"], 0.002);
    }
}

// TS: "nor is it used before any balance is read; resting stop: %s"
#[test]
fn it_is_not_used_before_any_balance_is_read() {
    for resting in [None, Some(59_000.0)] {
        let mut coin = Coin::hold(percent(1.0));
        coin.save(100.0, None);
        coin.no_row();
        coin.scene.balance_loaded = false;
        if let Some(price) = resting {
            coin.rest(price);
        }
        assert_eq!(coin.settle(), (vec![], vec![]));
    }
}

// TS: "changes nothing on a dollar market: %s"
#[test]
fn an_unlabelled_record_is_used_as_it_is_on_a_dollar_market() {
    for value in [50.0, 200.0] {
        let mut coin = Coin::hold(percent(1.0));
        coin.scene.market = market();
        (coin.scene.balance, coin.scene.balance_in_quote) = (10_000.0, true);
        coin.save(value, None);
        near(coin.placed(), 60_000.0 - value * 10.0);
    }
}

// TS: "ends with the trade: the next one saves its currency"
#[test]
fn the_next_trade_saves_its_currency() {
    let mut coin = Coin::hold(percent(1.0));
    coin.save(100.0, None);
    coin.frame();
    let positions = std::mem::take(&mut coin.scene.positions);
    coin.frame();
    assert!(coin.record().is_null());
    coin.scene.positions = positions;
    coin.frame();
    assert_eq!(coin.record()["currency"], "BTC");
}

// TEAL-643: 1% from 59,800, the farthest the venue takes; the saved number alone would stop far past it
#[test]
fn a_saved_number_alone_stays_inside_the_band_the_venue_taught() {
    let mut coin = past(100.0, 0.01);
    assert!(coin.placed().is_some_and(|at| at < 59_000.0));
    let mut coin = past(100.0, 0.01);
    let state = &mut coin.scene.state;
    state.learn_auto_stop_band(ACCOUNT, SYMBOL, PositionSide::Long, 100.0);
    near(coin.placed(), 59_202.0);
}

// TEAL-1162: the stop is cancelled while only the saved number gives a price
#[test]
fn a_cancelled_stop_is_never_placed_again_farther_than_the_last_one() {
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    coin.frame();
    coin.scene.orders = vec![];
    assert_eq!(coin.placed(), Some(59_000.0));
    // one this host placed and no frame ever showed counts too
    let mut coin = past(0.002, 1e-9);
    coin.frame();
    let placed = coin.scene.placed.first().copied();
    assert!(placed.is_some());
    assert_eq!(coin.last_written(), placed);
}

// Rust only: the bound is for a new stop; one of ours that rests farther is left where it is
#[test]
fn a_resting_stop_is_not_moved_to_the_last_price() {
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    coin.frame();
    coin.rest(58_000.0);
    assert_eq!(coin.settle(), (vec![], vec![]));
    coin.scene.orders = vec![];
    assert_eq!(
        coin.placed(),
        Some(59_000.0),
        "never farther, once it is gone"
    );
}

// Rust only: nearer is still allowed, and the current max loss alone may go farther
#[test]
fn the_last_price_only_bounds_a_stop_the_saved_number_alone_prices() {
    let mut coin = past(0.002, 1e-9);
    coin.rest(50_000.0);
    coin.scene.balance_loaded = false;
    coin.frame();
    coin.scene.balance_loaded = true;
    coin.scene.orders = vec![];
    near(coin.placed(), 58_824.0);
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    coin.frame();
    coin.scene.orders = vec![];
    coin.with_row(0.5);
    near(coin.placed(), CURRENT);
}

// Rust only: with the market past the last price, only a farther stop could rest: none is placed, and it is said
#[test]
fn no_stop_is_placed_once_the_market_passed_the_last_one() {
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    coin.frame();
    coin.scene.orders = vec![];
    coin.scene.last = 58_500.0;
    assert_eq!(coin.settle(), (vec![], vec![]));
    assert!(
        coin.says(&messages::auto_no_stop_none()),
        "{:?}",
        coin.warned
    );
    coin.scene.last = 59_800.0;
    assert_eq!(coin.placed(), Some(59_000.0));
}

// Rust only: the last price goes with the account to a new engine, and ends with the trade
#[test]
fn the_last_price_lives_as_long_as_the_trade() {
    let mut coin = past(100.0, 0.01);
    coin.rest(59_000.0);
    coin.frame();
    coin.scene.orders = vec![];
    let known = coin.scene.state.trade_memory();
    let frozen = coin.scene.state.frozen().clone();
    let mode = coin.scene.state.mode.clone();
    coin.scene.state = AutoStopState::new(mode, &json!(null), &frozen, &json!({}));
    coin.scene.maintainer = Default::default();
    coin.scene.state.take_on_trades(&known);
    assert_eq!(coin.placed(), Some(59_000.0));
    assert_eq!(coin.last_written(), Some(59_000.0));
    coin.scene.positions = vec![];
    coin.scene.orders = vec![];
    coin.frame();
    assert_eq!(coin.last_written(), None);
}
