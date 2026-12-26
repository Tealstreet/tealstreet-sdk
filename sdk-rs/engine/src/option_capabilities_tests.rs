//! A venue's option record refuses what the venue would refuse, before the venue
//! sees the command, and only on option markets.
use crate::book::Book;
use crate::capabilities::{OptionCapabilities, OptionGreeksSource, OptionRfq};
use crate::engine::{Action, Command, Cx, Engine, Event, Notice, Venue};
use crate::model::{
    DerivativeProduct, Limits, Market, MinMax, OrderSide, OrderType, PlaceOrderOpts, Precision,
    ProductKind, TimeInForce,
};
use crate::{ErrorKind, Outcome, Response, SocketId, TimerId, VenueError};

const OPTION: &str = "ETH-20261225-4000-C";
const PERP: &str = "ETH-PERP";

/// Derive's documented shape: no IV, resting reduce-only refused, greeks derived.
const RECORD: OptionCapabilities = OptionCapabilities {
    chain: true,
    account_greeks: OptionGreeksSource::Derived,
    iv_orders: false,
    market_orders: true,
    trigger_orders: true,
    resting_reduce_only: false,
    native_amend: true,
    time_in_force: &OptionCapabilities::EVERY_TIME_IN_FORCE,
    rfq: OptionRfq::None,
};

#[derive(Default)]
struct Probe {
    commands: Vec<Command>,
    chainless: bool,
}

impl Venue for Probe {
    type Pending = ();
    fn capabilities(&self) -> crate::Capabilities {
        crate::Capabilities {
            options: Some(OptionCapabilities {
                chain: !self.chainless,
                ..RECORD
            }),
            ..crate::Capabilities::BASE
        }
    }
    fn display_name(&self) -> Option<&str> {
        Some("Probe")
    }
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, command: Command) {
        self.commands.push(command);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

fn market(symbol: &str) -> Market {
    Market {
        id: symbol.into(),
        symbol: symbol.into(),
        pretty_symbol: None,
        base: "ETH".into(),
        quote: "USDC".into(),
        active: true,
        precision: Precision {
            amount: 0.01,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.01,
                max: 1000.,
            },
            leverage: MinMax { min: 1., max: 10. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(symbol == PERP),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn engine() -> Engine<Probe> {
    engine_for(Probe::default())
}

fn engine_for(probe: Probe) -> Engine<Probe> {
    let mut engine = crate::test_support::seeded_engine(probe);
    let store = engine.store_mut();
    store.set_markets(vec![market(PERP), market(OPTION)]);
    store.set_derivative_products(vec![DerivativeProduct {
        market: store.market_index(OPTION).unwrap(),
        kind: ProductKind::Call,
        underlying: "ETH".into(),
        expiry: Some(1_798_185_600_000.),
        strike: Some(4000.),
        settlement_asset: Some("USDC".into()),
        premium_asset: Some("USDC".into()),
        style: Some("european".into()),
        settlement: Some("cash".into()),
        chain: Some("ETHUSDC".into()),
        index: Some("ETHUSDC".into()),
        settlement_price: None,
    }]);
    engine
}

fn order(symbol: &str) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: symbol.into(),
        kind: OrderType::Limit,
        side: OrderSide::Sell,
        amount: 1.,
        price: Some(50.),
        trigger_price: None,
        max_slippage_pct: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: None,
        time_in_force: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: None,
        close: None,
        stp_mode: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}

/// The command's refusal, or `None` when it reached the venue.
fn send(engine: &mut Engine<Probe>, command: Command) -> Option<VenueError> {
    let before = engine.venue().commands.len();
    engine.handle(0., Event::Command(command));
    let actions = crate::test_support::prepared_actions(engine, 0.);
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Http(_))),
        "no request is sent for an option command here"
    );
    let failure = actions.into_iter().find_map(|action| match action {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
        _ => None,
    });
    assert_eq!(
        engine.venue().commands.len() == before,
        failure.is_some(),
        "a refused command never reaches the venue"
    );
    failure
}

#[test]
fn an_unsupported_option_shape_is_refused_not_sent_before_the_venue() {
    let mut engine = engine();
    let resting_reduce = PlaceOrderOpts {
        reduce_only: Some(true),
        ..order(OPTION)
    };
    let error = send(
        &mut engine,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order(OPTION), resting_reduce.clone()],
        },
    )
    .expect("the whole batch is refused");
    assert_eq!(
        error.message,
        "Probe options accept reduce-only only on market, IOC and FOK orders"
    );
    assert_eq!(error.kind, Some(ErrorKind::Unsupported));
    assert_eq!(error.outcome, Some(Outcome::NotSent));

    let iv = PlaceOrderOpts {
        implied_volatility: Some(0.6),
        price: None,
        ..order(OPTION)
    };
    let error = send(
        &mut engine,
        Command::PlaceOrders {
            command: 2,
            orders: vec![iv],
        },
    )
    .expect("IV refused");
    assert_eq!(
        error.message,
        "Probe options accept no implied-volatility price"
    );
}

#[test]
fn supported_option_shapes_and_every_perp_order_reach_the_venue() {
    let mut engine = engine();
    let ioc_reduce = PlaceOrderOpts {
        reduce_only: Some(true),
        time_in_force: Some(TimeInForce::ImmediateOrCancel),
        ..order(OPTION)
    };
    let perp_reduce = PlaceOrderOpts {
        reduce_only: Some(true),
        ..order(PERP)
    };
    assert!(
        send(
            &mut engine,
            Command::PlaceOrders {
                command: 1,
                orders: vec![ioc_reduce, perp_reduce],
            },
        )
        .is_none()
    );
}

#[test]
fn reads_the_record_lacks_are_refused() {
    let mut engine = engine();
    let error = send(&mut engine, Command::FetchAccountGreeks { command: 1 })
        .expect("derived greeks are summed by hosts, not fetched");
    assert_eq!(error.message, "Probe options report no account greeks");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

#[test]
fn a_record_without_a_chain_refuses_both_chain_reads() {
    let mut engine = engine_for(Probe {
        chainless: true,
        ..Probe::default()
    });
    let query = serde_json::from_str(r#"{"underlying":"ETH"}"#).unwrap();
    for command in [
        Command::FetchOptionChains { command: 1 },
        Command::FetchOptionChain { command: 2, query },
    ] {
        let error = send(&mut engine, command).expect("no chain is published");
        assert_eq!(error.message, "Probe options publish no option chain");
        assert_eq!(error.kind, Some(ErrorKind::Unsupported));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }
}
