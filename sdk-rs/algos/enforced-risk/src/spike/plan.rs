//! An action spec becomes concrete orders against the account as it stands (§1, §6.1 of
//! `docs/plans/SPIKE_TRIGGERS_v1.md`). Sizes leave here in the venue's native unit, rounded to its
//! lot step; the host's write path may still size an opening down, and reports what it sent.

use safe_cex_num::{round_to_nearest_multiple, round_to_nearest_multiple_down};
use serde::{Deserialize, Serialize};

use super::rules::{CloseSide, Execution, Side, SpikeActionSpec};
use crate::currency::native_position_size;
use crate::port::native_lot_step;
use crate::types::{Market, OrderSide, Position, PositionMode, PositionSide};

/// What planning reads: the account's markets (every one: `configure` refuses a rule whose symbol
/// none lists), its positions, locks, hedge mode and the labels Auto SL is maintained under.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountView {
    /// The exchange id. Required: MEXC's lot step reads in other units than its order sizes.
    pub venue: String,
    #[serde(default)]
    pub markets: Vec<Market>,
    #[serde(default)]
    pub positions: Vec<Position>,
    /// Position legs the trader locked (TEAL-386, only while locks are on): never reduced here.
    #[serde(default)]
    pub locked: Vec<LockedLeg>,
    /// The account is in hedge mode, which a flat account's positions cannot show.
    #[serde(default)]
    pub hedged: bool,
    /// The labels this host maintains Auto SL under: a rule's `open` runs only where its own
    /// label's stops are maintained (§6).
    #[serde(default)]
    pub auto_stop_labels: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LockedLeg {
    pub symbol: String,
    pub side: PositionSide,
}

impl AccountView {
    pub fn market(&self, symbol: &str) -> Option<&Market> {
        self.markets.iter().find(|market| market.symbol == symbol)
    }

    /// The market's lot in the unit order sizes are sent in, which `precision.amount` is not on MEXC.
    pub(crate) fn lot_step(&self, market: &Market) -> Option<f64> {
        native_lot_step(market, &self.venue)
    }

    pub(crate) fn is_locked(&self, symbol: &str, side: PositionSide) -> bool {
        self.locked
            .iter()
            .any(|leg| leg.symbol == symbol && leg.side == side)
    }

    fn positions<'a>(&'a self, symbol: &'a str) -> impl Iterator<Item = &'a Position> + 'a {
        self.positions
            .iter()
            .filter(move |position| position.symbol == symbol)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "style", rename_all = "camelCase")]
pub enum PlannedExecution {
    Market,
    Chase,
    /// Rests at `price` (the measured price, rounded to the passive side) for `rest_ms`.
    #[serde(rename_all = "camelCase")]
    Limit {
        price: f64,
        rest_ms: f64,
    },
}

/// One order for the host's gated write path. Never an engine command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SpikeAction {
    /// Close `size` of the `position_side` leg, through the host's position-close policy.
    #[serde(rename_all = "camelCase")]
    Close {
        symbol: String,
        position_side: PositionSide,
        side: OrderSide,
        size: f64,
        execution: PlannedExecution,
    },
    #[serde(rename_all = "camelCase")]
    ReduceOnly {
        symbol: String,
        side: OrderSide,
        size: f64,
        execution: PlannedExecution,
    },
    /// An opening order: the host's enforced-risk gate and Auto SL apply.
    #[serde(rename_all = "camelCase")]
    Open {
        symbol: String,
        side: OrderSide,
        size: f64,
        execution: PlannedExecution,
    },
}

impl SpikeAction {
    pub fn size(&self) -> f64 {
        match self {
            SpikeAction::Close { size, .. }
            | SpikeAction::ReduceOnly { size, .. }
            | SpikeAction::Open { size, .. } => *size,
        }
    }

    pub fn execution(&self) -> PlannedExecution {
        match self {
            SpikeAction::Close { execution, .. }
            | SpikeAction::ReduceOnly { execution, .. }
            | SpikeAction::Open { execution, .. } => *execution,
        }
    }
}

/// Why an action planned no order. Each is reported; none is an error to retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanSkip {
    /// The account lists no market for the symbol.
    NoMarket,
    /// A `close` found no open position on its side.
    NoPosition,
    /// The position's native size is unknown (conflicting or missing evidence).
    UnknownPosition,
    /// The size rounds to zero at the lot step.
    SizeRoundsToZero,
    /// The market's precision or contract size is unusable.
    BadMarket,
    /// The leg it would reduce is locked; automation never overrides a lock.
    Locked,
    /// A spot market, where reduce-only is not enforced.
    Spot,
    /// An `open` on a host that does not maintain Auto SL under the rule's label.
    NoAutoStop,
    /// An `open` with the `chase` style, which cannot carry a stop.
    OpeningChase,
}

fn order_side(side: Side) -> OrderSide {
    match side {
        Side::Buy => OrderSide::Buy,
        Side::Sell => OrderSide::Sell,
    }
}

fn closing_side(position: PositionSide) -> OrderSide {
    match position {
        PositionSide::Long => OrderSide::Sell,
        PositionSide::Short => OrderSide::Buy,
    }
}

fn step_ok(step: f64) -> bool {
    step.is_finite() && step > 0.0
}

/// The measured price rounded toward the passive side, so a limit never pays more than the trade
/// that triggered it: a buy rounds down, a sell up (a quotient within 1e-12 of a step is that step).
pub fn passive_limit_price(price: f64, side: OrderSide, tick: f64) -> f64 {
    match side {
        OrderSide::Buy => round_to_nearest_multiple_down(price, tick),
        OrderSide::Sell => -round_to_nearest_multiple_down(-price, tick),
    }
}

fn execution(
    execution: &Execution,
    side: OrderSide,
    measured: f64,
    window_ms: f64,
    market: &Market,
) -> Result<PlannedExecution, PlanSkip> {
    Ok(match execution {
        Execution::Market {} => PlannedExecution::Market,
        Execution::Chase {} => PlannedExecution::Chase,
        Execution::Limit { rest_ms } => {
            if !step_ok(market.precision.price) {
                return Err(PlanSkip::BadMarket);
            }
            PlannedExecution::Limit {
                price: passive_limit_price(measured, side, market.precision.price),
                rest_ms: rest_ms.unwrap_or(window_ms),
            }
        }
    })
}

/// Base units to the venue's native size: contracts of `contract_size` base on a linear market, of
/// `contract_size` quote on an inverse one (valued at the measured price).
fn native_of_base(base: f64, market: &Market, measured: f64) -> Option<f64> {
    let contract_size = market.contract_size.unwrap_or(1.0);
    let contract_size = if contract_size == 0.0 {
        1.0
    } else {
        contract_size
    };
    if !step_ok(contract_size) {
        return None;
    }
    let native = if market.is_inverse == Some(true) {
        base * measured / contract_size
    } else {
        base / contract_size
    };
    native.is_finite().then_some(native)
}

/// A planned order checked again when it is sent, for what can change while it waits: a lock, the
/// labels Auto SL is maintained under, a market turning out to be spot.
pub fn recheck(action: &SpikeAction, label: &str, view: &AccountView) -> Result<(), PlanSkip> {
    let symbol = match action {
        SpikeAction::Close { symbol, .. }
        | SpikeAction::ReduceOnly { symbol, .. }
        | SpikeAction::Open { symbol, .. } => symbol.as_str(),
    };
    let market = view.market(symbol).ok_or(PlanSkip::NoMarket)?;
    if market.is_spot == Some(true) {
        return Err(PlanSkip::Spot);
    }
    let reduced_by = |side: OrderSide| match side {
        OrderSide::Sell => PositionSide::Long,
        OrderSide::Buy => PositionSide::Short,
    };
    match action {
        SpikeAction::Close { position_side, .. } if view.is_locked(symbol, *position_side) => {
            Err(PlanSkip::Locked)
        }
        SpikeAction::ReduceOnly { side, .. } if view.is_locked(symbol, reduced_by(*side)) => {
            Err(PlanSkip::Locked)
        }
        SpikeAction::Open { side, .. } => {
            let hedged = view.hedged
                || view
                    .positions(symbol)
                    .any(|position| position.position_mode == Some(PositionMode::Hedged));
            if !hedged && view.is_locked(symbol, reduced_by(*side)) {
                return Err(PlanSkip::Locked);
            }
            if !view
                .auto_stop_labels
                .iter()
                .any(|maintained| maintained == label)
            {
                return Err(PlanSkip::NoAutoStop);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Plan one action spec. A `close` with `side: any` on a hedged account yields one order per leg.
/// Returns the orders, or why there are none.
pub fn plan(
    spec: &SpikeActionSpec,
    label: &str,
    symbol: &str,
    measured: f64,
    window_ms: f64,
    view: &AccountView,
) -> Result<Vec<SpikeAction>, PlanSkip> {
    let market = view.market(symbol).ok_or(PlanSkip::NoMarket)?;
    if market.is_spot == Some(true) {
        return Err(PlanSkip::Spot);
    }
    let lot = view.lot_step(market).ok_or(PlanSkip::BadMarket)?;
    if let SpikeActionSpec::Open { execution, .. } = spec {
        if matches!(execution, Execution::Chase {}) {
            return Err(PlanSkip::OpeningChase);
        }
        if !view
            .auto_stop_labels
            .iter()
            .any(|maintained| maintained == label)
        {
            return Err(PlanSkip::NoAutoStop);
        }
    }
    match spec {
        SpikeActionSpec::Close {
            percent,
            side,
            execution: style,
        } => {
            let legs: Vec<&Position> = view
                .positions(symbol)
                .filter(|position| match side {
                    CloseSide::Long => position.side == PositionSide::Long,
                    CloseSide::Short => position.side == PositionSide::Short,
                    CloseSide::Any => true,
                })
                .collect();
            let mut orders = Vec::new();
            let mut skip = PlanSkip::NoPosition;
            for position in legs {
                if view.is_locked(symbol, position.side) {
                    skip = PlanSkip::Locked;
                    continue;
                }
                let Some(native) = native_position_size(position, market) else {
                    skip = PlanSkip::UnknownPosition;
                    continue;
                };
                if native <= 0.0 {
                    continue;
                }
                // a full close sends the native size as reported, never re-rounded
                let size = if *percent >= 100.0 {
                    native
                } else {
                    round_to_nearest_multiple(native * percent / 100.0, lot).min(native)
                };
                if size <= 0.0 {
                    skip = PlanSkip::SizeRoundsToZero;
                    continue;
                }
                let order_side = closing_side(position.side);
                orders.push(SpikeAction::Close {
                    symbol: symbol.to_owned(),
                    position_side: position.side,
                    side: order_side,
                    size,
                    execution: execution(style, order_side, measured, window_ms, market)?,
                });
            }
            if orders.is_empty() {
                return Err(skip);
            }
            Ok(orders)
        }
        SpikeActionSpec::ReduceOnly {
            side,
            size,
            execution: style,
        }
        | SpikeActionSpec::Open {
            side,
            size,
            execution: style,
        } => {
            let opening = matches!(spec, SpikeActionSpec::Open { .. });
            // a reduce-only sell reduces the long leg, a buy the short one
            let reduces = match side {
                Side::Sell => PositionSide::Long,
                Side::Buy => PositionSide::Short,
            };
            // on a one-way account an opening against a locked leg would reduce it first
            let hedged = view.hedged
                || view
                    .positions(symbol)
                    .any(|position| position.position_mode == Some(PositionMode::Hedged));
            if (!opening || !hedged) && view.is_locked(symbol, reduces) {
                return Err(PlanSkip::Locked);
            }
            let native = native_of_base(*size, market, measured).ok_or(PlanSkip::BadMarket)?;
            // an opening never rounds up past what was asked; a reduce-only goes to the nearest lot
            let native = if opening {
                round_to_nearest_multiple_down(native, lot)
            } else {
                round_to_nearest_multiple(native, lot)
            };
            if native <= 0.0 {
                return Err(PlanSkip::SizeRoundsToZero);
            }
            let side = order_side(*side);
            let execution = execution(style, side, measured, window_ms, market)?;
            let symbol = symbol.to_owned();
            Ok(vec![if opening {
                SpikeAction::Open {
                    symbol,
                    side,
                    size: native,
                    execution,
                }
            } else {
                SpikeAction::ReduceOnly {
                    symbol,
                    side,
                    size: native,
                    execution,
                }
            }])
        }
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::types::Precision;

    pub fn market(symbol: &str, amount: f64, price: f64, contract_size: Option<f64>) -> Market {
        Market {
            symbol: symbol.into(),
            base: "BTC".into(),
            quote: "USDT".into(),
            precision: Precision { amount, price },
            contract_size,
            is_inverse: None,
            is_spot: None,
            option: None,
            info: None,
            taker_fee: None,
        }
    }

    pub fn position(symbol: &str, side: PositionSide, contracts: f64) -> Position {
        Position {
            symbol: symbol.into(),
            side,
            entry_price: 42_000.0,
            notional: Some(contracts * 42_000.0),
            contracts,
            position_mode: Some(PositionMode::OneWay),
            extra: None,
        }
    }

    pub fn btc_view(long: f64) -> AccountView {
        AccountView {
            venue: "binance".into(),
            markets: vec![market("BTCUSDT", 0.001, 0.1, None)],
            positions: if long > 0.0 {
                vec![position("BTCUSDT", PositionSide::Long, long)]
            } else {
                vec![]
            },
            locked: vec![],
            hedged: false,
            auto_stop_labels: vec!["Main".into()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::types::PositionMode;

    fn close(percent: f64, side: CloseSide, execution: Execution) -> SpikeActionSpec {
        SpikeActionSpec::Close {
            percent,
            side,
            execution,
        }
    }

    #[test]
    fn close_half_rounds_to_the_lot() {
        let orders = plan(
            &close(50.0, CloseSide::Any, Execution::Market {}),
            "Main",
            "BTCUSDT",
            42_000.0,
            60_000.0,
            &btc_view(1.004),
        )
        .unwrap();
        assert_eq!(
            orders,
            vec![SpikeAction::Close {
                symbol: "BTCUSDT".into(),
                position_side: PositionSide::Long,
                side: OrderSide::Sell,
                size: 0.502,
                execution: PlannedExecution::Market,
            }]
        );
    }

    /// MEXC: sizes are contracts of 100 DOGE while `precision.amount` is 100 DOGE, so a lot is 1.
    /// Its position rows count DOGE.
    fn mexc_view(contracts: f64) -> AccountView {
        AccountView {
            venue: "mexc".into(),
            markets: vec![market("DOGE_USDT", 100.0, 0.00001, Some(100.0))],
            positions: vec![position("DOGE_USDT", PositionSide::Long, contracts * 100.0)],
            auto_stop_labels: vec!["Main".into()],
            ..Default::default()
        }
    }

    fn mexc_size(spec: &SpikeActionSpec, view: &AccountView) -> Result<f64, PlanSkip> {
        plan(spec, "Main", "DOGE_USDT", 0.2, 60_000.0, view).map(|orders| orders[0].size())
    }

    #[test]
    fn mexc_sizes_round_to_whole_contracts_not_to_the_base_step() {
        let view = mexc_view(130.0);
        let half = close(50.0, CloseSide::Any, Execution::Market {});
        assert_eq!(mexc_size(&half, &view), Ok(65.0));
        let open = SpikeActionSpec::Open {
            side: Side::Buy,
            size: 5_050.0,
            execution: Execution::Market {},
        };
        assert_eq!(mexc_size(&open, &view), Ok(50.0));
        let reduce = SpikeActionSpec::ReduceOnly {
            side: Side::Sell,
            size: 5_050.0,
            execution: Execution::Market {},
        };
        assert_eq!(mexc_size(&reduce, &view), Ok(51.0));
    }

    #[test]
    fn a_mexc_market_without_a_contract_size_is_refused() {
        let mut view = mexc_view(130.0);
        view.markets[0].contract_size = None;
        let half = close(50.0, CloseSide::Any, Execution::Market {});
        assert_eq!(mexc_size(&half, &view), Err(PlanSkip::BadMarket));
    }

    #[test]
    fn a_close_that_rounds_up_never_exceeds_the_position() {
        // 90% of 0.0018 is 0.00162, which rounds to 0.002: the close is capped at 0.0018
        let orders = plan(
            &close(90.0, CloseSide::Any, Execution::Market {}),
            "Main",
            "BTCUSDT",
            42_000.0,
            60_000.0,
            &btc_view(0.0018),
        )
        .unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].size(), 0.0018);
    }

    #[test]
    fn a_full_close_keeps_the_reported_size() {
        let orders = plan(
            &close(100.0, CloseSide::Long, Execution::Market {}),
            "Main",
            "BTCUSDT",
            1.0,
            1.0,
            &btc_view(1.0034),
        )
        .unwrap();
        assert_eq!(orders[0].size(), 1.0034);
    }

    #[test]
    fn close_skips_with_a_reason() {
        let spec = close(50.0, CloseSide::Short, Execution::Market {});
        assert_eq!(
            plan(&spec, "Main", "BTCUSDT", 1.0, 1.0, &btc_view(1.0)),
            Err(PlanSkip::NoPosition)
        );
        let spec = close(1.0, CloseSide::Any, Execution::Market {});
        assert_eq!(
            plan(&spec, "Main", "BTCUSDT", 1.0, 1.0, &btc_view(0.01)),
            Err(PlanSkip::SizeRoundsToZero)
        );
        assert_eq!(
            plan(&spec, "Main", "ETHUSDT", 1.0, 1.0, &btc_view(1.0)),
            Err(PlanSkip::NoMarket)
        );
    }

    #[test]
    fn close_any_on_a_hedged_account_closes_each_leg() {
        let mut view = btc_view(0.0);
        view.positions = vec![
            position("BTCUSDT", PositionSide::Long, 2.0),
            position("BTCUSDT", PositionSide::Short, 1.0),
        ];
        for p in &mut view.positions {
            p.position_mode = Some(PositionMode::Hedged);
        }
        let orders = plan(
            &close(50.0, CloseSide::Any, Execution::Market {}),
            "Main",
            "BTCUSDT",
            1.0,
            1.0,
            &view,
        )
        .unwrap();
        let sides: Vec<(OrderSide, f64)> = orders
            .iter()
            .map(|o| match o {
                SpikeAction::Close { side, size, .. } => (*side, *size),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(sides, vec![(OrderSide::Sell, 1.0), (OrderSide::Buy, 0.5)]);
    }

    #[test]
    fn base_sizes_convert_through_the_contract_size() {
        let view = AccountView {
            venue: "binance".into(),
            markets: vec![market("BTCUSDT", 1.0, 0.1, Some(0.001))],
            positions: vec![],
            locked: vec![],
            hedged: false,
            auto_stop_labels: vec!["Main".into()],
        };
        let open = SpikeActionSpec::Open {
            side: Side::Buy,
            size: 0.5,
            execution: Execution::Market {},
        };
        assert_eq!(
            plan(&open, "Main", "BTCUSDT", 42_000.0, 1.0, &view).unwrap()[0].size(),
            500.0
        );
        let open = SpikeActionSpec::Open {
            side: Side::Buy,
            size: 0.0004,
            execution: Execution::Market {},
        };
        assert_eq!(
            plan(&open, "Main", "BTCUSDT", 42_000.0, 1.0, &view),
            Err(PlanSkip::SizeRoundsToZero)
        );
    }

    #[test]
    fn inverse_base_sizes_are_valued_at_the_measured_price() {
        let mut inverse = market("BTCUSD", 1.0, 0.5, Some(100.0));
        inverse.is_inverse = Some(true);
        let view = AccountView {
            venue: "binance".into(),
            markets: vec![inverse],
            positions: vec![],
            locked: vec![],
            hedged: false,
            auto_stop_labels: vec!["Main".into()],
        };
        let reduce = SpikeActionSpec::ReduceOnly {
            side: Side::Sell,
            size: 0.5,
            execution: Execution::Market {},
        };
        // 0.5 BTC at 42,180 is 21,090 USD, 210.9 contracts of 100 USD -> 211
        assert_eq!(
            plan(&reduce, "Main", "BTCUSD", 42_180.0, 1.0, &view).unwrap()[0].size(),
            211.0
        );
    }

    #[test]
    fn openings_round_down_and_reduce_only_to_nearest() {
        let view = btc_view(0.0);
        let open = SpikeActionSpec::Open {
            side: Side::Sell,
            size: 0.5009,
            execution: Execution::Market {},
        };
        assert_eq!(
            plan(&open, "Main", "BTCUSDT", 1.0, 1.0, &view).unwrap()[0].size(),
            0.5
        );
        let reduce = SpikeActionSpec::ReduceOnly {
            side: Side::Sell,
            size: 0.5009,
            execution: Execution::Market {},
        };
        assert_eq!(
            plan(&reduce, "Main", "BTCUSDT", 1.0, 1.0, &view).unwrap()[0].size(),
            0.501
        );
    }

    #[test]
    fn limits_rest_at_the_measured_price_on_the_passive_side() {
        let view = btc_view(0.0);
        let spec = |side| SpikeActionSpec::Open {
            side,
            size: 0.5,
            execution: Execution::Limit { rest_ms: None },
        };
        let buy = plan(
            &spec(Side::Buy),
            "Main",
            "BTCUSDT",
            42_180.07,
            60_000.0,
            &view,
        )
        .unwrap();
        assert_eq!(
            buy[0].execution(),
            PlannedExecution::Limit {
                price: 42_180.0,
                rest_ms: 60_000.0
            }
        );
        let sell = plan(
            &spec(Side::Sell),
            "Main",
            "BTCUSDT",
            42_180.01,
            60_000.0,
            &view,
        )
        .unwrap();
        assert_eq!(
            sell[0].execution(),
            PlannedExecution::Limit {
                price: 42_180.1,
                rest_ms: 60_000.0
            }
        );
        // a price already on the tick stays there, despite float noise in the quotient
        let sell = plan(
            &spec(Side::Sell),
            "Main",
            "BTCUSDT",
            42_180.1,
            60_000.0,
            &view,
        )
        .unwrap();
        assert_eq!(
            sell[0].execution(),
            PlannedExecution::Limit {
                price: 42_180.1,
                rest_ms: 60_000.0
            }
        );
        let rest = SpikeActionSpec::Open {
            side: Side::Buy,
            size: 0.5,
            execution: Execution::Limit {
                rest_ms: Some(5_000.0),
            },
        };
        assert_eq!(
            plan(&rest, "Main", "BTCUSDT", 42_180.0, 60_000.0, &view).unwrap()[0].execution(),
            PlannedExecution::Limit {
                price: 42_180.0,
                rest_ms: 5_000.0
            }
        );
    }

    #[test]
    fn locked_legs_are_never_reduced() {
        let mut view = btc_view(1.0);
        view.locked = vec![LockedLeg {
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
        }];
        let spec = close(50.0, CloseSide::Any, Execution::Market {});
        assert_eq!(
            plan(&spec, "Main", "BTCUSDT", 1.0, 1.0, &view),
            Err(PlanSkip::Locked)
        );
        let reduce = SpikeActionSpec::ReduceOnly {
            side: Side::Sell,
            size: 0.5,
            execution: Execution::Market {},
        };
        assert_eq!(
            plan(&reduce, "Main", "BTCUSDT", 1.0, 1.0, &view),
            Err(PlanSkip::Locked)
        );
        // an opening and a reduce-only on the other leg still go
        let buy = SpikeActionSpec::ReduceOnly {
            side: Side::Buy,
            size: 0.5,
            execution: Execution::Market {},
        };
        assert!(plan(&buy, "Main", "BTCUSDT", 1.0, 1.0, &view).is_ok());
        // one-way: an open buy adds to the locked long, an open sell would reduce it
        let open = |side| SpikeActionSpec::Open {
            side,
            size: 0.5,
            execution: Execution::Market {},
        };
        assert!(plan(&open(Side::Buy), "Main", "BTCUSDT", 1.0, 1.0, &view).is_ok());
        assert_eq!(
            plan(&open(Side::Sell), "Main", "BTCUSDT", 1.0, 1.0, &view),
            Err(PlanSkip::Locked)
        );
        // hedged: an open sell is its own short leg
        view.positions[0].position_mode = Some(PositionMode::Hedged);
        assert!(plan(&open(Side::Sell), "Main", "BTCUSDT", 1.0, 1.0, &view).is_ok());
    }

    #[test]
    fn unknown_position_size_is_not_a_zero() {
        let mut view = btc_view(1.0);
        view.positions[0].contracts = f64::NAN;
        let spec = close(50.0, CloseSide::Any, Execution::Market {});
        assert_eq!(
            plan(&spec, "Main", "BTCUSDT", 1.0, 1.0, &view),
            Err(PlanSkip::UnknownPosition)
        );
    }
}
