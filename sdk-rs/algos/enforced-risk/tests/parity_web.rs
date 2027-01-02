//! NX-tier parity: the web host's modules in the NX checkout at `ENFORCED_RISK_NX_ROOT` are the oracle for
//! `host/`; `parity/web/oracle.ts` prints their answers to seeded cases and any divergence fails. The checks are
//! `#[ignore]`d without an NX checkout; run them with `--include-ignored`, and one family by its test name.

mod parity {
    pub mod diff;
    #[allow(dead_code)] // the case rewrite is `parity.rs`'s; this binary uses the book half
    pub mod legacy;
}

use parity::diff::diff;
use parity::legacy;
use safe_cex_enforced_risk::host::closed_trade::{SideAsk, SidePosition, TradesView, lists_live};
use safe_cex_enforced_risk::host::maintainer::{
    Action, AmountLimits, CorePricing, Event, MaintainerState, OrdersRead, PassContext, PassStep,
    SendResult, SidePass, StopLots, StoreView, opening_on_its_way, placement_amount_of, side_open,
};
use safe_cex_enforced_risk::host::messages::{self, RuntimeMessage};
use safe_cex_enforced_risk::host::opening::{
    AutoStopRefusalReason, OpeningDecision, OpeningOptions, auto_stop_worded, auto_stop_wording,
    decide_enforced_risk_opening, past_max_loss_alone,
};
use safe_cex_enforced_risk::host::owned_record::{merge_auto_stop_owned, read_auto_stop_owned};
use safe_cex_enforced_risk::host::planned_stops::{
    HoldDecision, PlannedStopEffect, PlannedStopObservation, PlannedStopSide, PlannedStopTracker,
    SideKey, decide_hold,
};
use safe_cex_enforced_risk::host::state::{
    AutoStopState, HostPosition, is_full_slot_stop, is_full_stop, is_loss_stop_for, stop_row_id,
    stop_trigger_of,
};
use safe_cex_enforced_risk::host::telemetry::FailureFields;
use safe_cex_enforced_risk::js::book;
use safe_cex_enforced_risk::js::wire::{Wire, obj};
use safe_cex_enforced_risk::settings::with_enforced_risk_defaults;
use safe_cex_enforced_risk::types::{
    AutoStopOpening, BracketEntry, Candidate, GateMode, Market, Order, OrderSide, Position,
    PositionSide, StopState, WorkingEntry,
};
use safe_cex_enforced_risk::venues::{
    AutoStopVenueSupport, attached_stop_held_by, attaches_stop_on_resting, auto_stop_venue_support,
    cannot_amend_stops, is_coinbase_drb_perp,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

const ACCOUNT: &str = "main";
const SYMBOL: &str = "SYM";
const T0: f64 = 1_765_800_000_000.0;
/// Every family the oracle prints; one printed by only one side fails.
const FAMILIES: [&str; 24] = [
    "web.ownedRecord",
    "web.ownership",
    "web.autoStopOptionsOf",
    "web.coreBookOf",
    "web.decideOpening",
    "web.attachedStop",
    "web.autoStopWorded",
    "web.attachedStopVenues",
    "web.pastMaxLossAlone",
    "web.placementAmountOf",
    "web.stopLots",
    "web.maintainer",
    "web.closedTrade",
    "web.savedMaxLoss",
    "web.restingEntryStop",
    "web.restingMaxLoss",
    "web.coinbase",
    "web.maintainerBooks",
    "web.blofinSlot",
    "web.coinbaseEntryStop",
    "web.lateReplacement",
    "web.gatheredStops",
    "web.repeatedAdds",
    "web.plannedStops",
];

fn side_of(wire: &Wire) -> PositionSide {
    wire.read().unwrap()
}

fn orders_of(wire: &Wire) -> Vec<Rc<Order>> {
    wire.read::<Vec<Order>>()
        .unwrap()
        .into_iter()
        .map(Rc::new)
        .collect()
}

/// The store's position rows: the crate's `Position` and the `liquidationPrice` it does not carry.
/// A read that proved nothing.
fn unread() -> SendResult {
    SendResult::Failed {
        message: String::new(),
        may_have_taken_effect: false,
        fields: FailureFields::default(),
    }
}

fn positions_of(wire: &Wire) -> Vec<HostPosition> {
    wire.arr()
        .unwrap()
        .iter()
        .map(|row| HostPosition {
            position: row.read::<Position>().unwrap(),
            liquidation_price: row
                .opt("liquidationPrice")
                .and_then(|price| price.maybe_number().unwrap()),
        })
        .collect()
}

/// The case's settings as the oracle's `settle` stores them.
fn state_of(input: &Wire) -> AutoStopState {
    let mode = input
        .opt("mode")
        .map_or(serde_json::Value::Null, Wire::to_json);
    let mut settings = with_enforced_risk_defaults(&mode);
    settings.min_stop_distance_percent = Some(legacy::LEGACY_STOP_DISTANCE_PERCENT);
    let owned = input.opt("record").or(input.opt("owned"));
    AutoStopState::new(
        settings,
        &owned.map_or(serde_json::Value::Null, Wire::to_json),
        &input
            .opt("frozen")
            .map_or(serde_json::json!({}), Wire::to_json),
        &serde_json::json!({}),
    )
}

fn object(members: Vec<(&str, Wire)>) -> Wire {
    Wire::Obj(
        members
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn id_or_null(order: Option<Rc<Order>>) -> Wire {
    order.map_or(Wire::Null, |o| Wire::Str(o.id.clone()))
}

/// A runtime message as the oracle reads it back from the web's i18n calls: key, params, text.
fn message_wire(message: &RuntimeMessage) -> Wire {
    Wire::from_json(serde_json::to_value(message).expect("a runtime message serializes")).unwrap()
}

fn worded_wire(message: Option<RuntimeMessage>) -> Wire {
    message.as_ref().map_or(Wire::Null, message_wire)
}

fn reason_text(reason: AutoStopRefusalReason) -> &'static str {
    match reason {
        AutoStopRefusalReason::NotEnforced => "notEnforced",
        AutoStopRefusalReason::Flat => "flat",
        AutoStopRefusalReason::Unknown => "unknown",
        AutoStopRefusalReason::PastMaxLoss => "pastMaxLoss",
        AutoStopRefusalReason::NoFit => "noFit",
        AutoStopRefusalReason::Liquidation => "liquidation",
        AutoStopRefusalReason::StopLimit => "stopLimit",
        AutoStopRefusalReason::AttachedStop => "attachedStop",
        AutoStopRefusalReason::AttachedStopUnread => "attachedStopUnread",
    }
}

fn run(family: &str, input: &Wire) -> Option<Wire> {
    let now = || input.get("now").num().unwrap();
    let exchange = || input.get("exchangeName").str().unwrap().to_string();
    let book_orders = || orders_of(input.get("book").get("orders"));
    let seeded_state = || {
        let mut state = state_of(input);
        if input.get("noteLegs").is_true() {
            state.note_own_attached_legs(ACCOUNT, &exchange(), &book_orders(), now());
        }
        state
    };
    Some(match family {
        "web.ownedRecord" => {
            let a = read_auto_stop_owned(&input.get("a").to_json());
            let b = read_auto_stop_owned(&input.get("b").to_json());
            object(vec![
                (
                    "merged",
                    merge_auto_stop_owned(&a, &b).map_or(Wire::Null, |merged| {
                        Wire::from_json(merged.to_json()).unwrap()
                    }),
                ),
                ("read", Wire::from_json(a.to_json()).unwrap()),
            ])
        }
        "web.ownership" => {
            let state = seeded_state();
            let orders = book_orders();
            let name = exchange();
            let rows = orders
                .iter()
                .map(|order| {
                    object(vec![
                        (
                            "owns",
                            Wire::Bool(state.owns_auto_stop(order, &orders, ACCOUNT, now())),
                        ),
                        (
                            "lossLong",
                            Wire::Bool(is_loss_stop_for(order, SYMBOL, PositionSide::Long)),
                        ),
                        (
                            "lossShort",
                            Wire::Bool(is_loss_stop_for(order, SYMBOL, PositionSide::Short)),
                        ),
                        (
                            "trigger",
                            stop_trigger_of(order).map_or(Wire::Null, Wire::Num),
                        ),
                        ("full", Wire::Bool(is_full_stop(order))),
                        ("fullSlot", Wire::Bool(is_full_slot_stop(order, &name))),
                    ])
                })
                .collect();
            let side = |side| {
                object(vec![
                    (
                        "whole",
                        id_or_null(state.whole_stop_of(
                            ACCOUNT,
                            &orders,
                            &orders,
                            SYMBOL,
                            side,
                            now(),
                        )),
                    ),
                    (
                        "traderSlot",
                        id_or_null(state.trader_full_slot_stop(
                            ACCOUNT,
                            &orders,
                            SYMBOL,
                            side,
                            &name,
                            now(),
                        )),
                    ),
                    (
                        "besideTakeProfit",
                        id_or_null(state.own_stop_beside_new_take_profit(
                            ACCOUNT,
                            &name,
                            &orders,
                            SYMBOL,
                            side,
                            (0.0, false),
                            now(),
                        )),
                    ),
                ])
            };
            object(vec![
                ("rows", Wire::Arr(rows)),
                ("long", side(PositionSide::Long)),
                ("short", side(PositionSide::Short)),
            ])
        }
        "web.autoStopOptionsOf" => {
            let state = seeded_state();
            let orders = book_orders();
            let positions = positions_of(input.get("book").get("positions"));
            let entries: Vec<WorkingEntry> = input
                .get("book")
                .maybe("extraEntries")
                .unwrap()
                .unwrap_or_default();
            let side = side_of(input.get("side"));
            let options =
                state.auto_stop_options_of(ACCOUNT, &orders, &positions, SYMBOL, side, now());
            let owns_stop = options
                .owns_stop
                .clone()
                .expect("autoStopOptionsOf passes ownsStop");
            let owns_entry = options
                .owns_entry_bracket
                .clone()
                .expect("autoStopOptionsOf passes ownsEntryBracket");
            let mut members = vec![
                (
                    "ownsStop",
                    Wire::Arr(
                        orders
                            .iter()
                            .map(|o| Wire::Bool((owns_stop.0)(o)))
                            .collect(),
                    ),
                ),
                (
                    "ownsEntryBracket",
                    Wire::Arr(
                        orders
                            .iter()
                            .map(|o| Wire::Bool((owns_entry.0)(BracketEntry::Order(o))))
                            .chain(
                                entries
                                    .iter()
                                    .map(|e| Wire::Bool((owns_entry.0)(BracketEntry::Entry(e)))),
                            )
                            .collect(),
                    ),
                ),
            ];
            if let Some(id) = options.stop_order_id {
                members.push(("stopOrderId", Wire::Str(id)));
            }
            if let Some(price) = options.liquidation_price {
                members.push(("liquidationPrice", Wire::Num(price)));
            }
            object(members)
        }
        "web.coreBookOf" => {
            let state = seeded_state();
            let name = exchange();
            let exchange_name = input.get("withExchange").is_true().then_some(name.as_str());
            book::out(&state.core_book_of(
                &book::build(input.get("book")).unwrap(),
                ACCOUNT,
                SYMBOL,
                side_of(input.get("side")),
                exchange_name,
                now(),
            ))
        }
        "web.decideOpening" | "web.attachedStop" => {
            let mut state = seeded_state();
            let name = exchange();
            let candidate: Candidate = input.get("candidate").read().unwrap();
            let mode: GateMode = input.get("gateMode").read().unwrap();
            let options = OpeningOptions {
                account: ACCOUNT,
                exchange_name: input.get("withExchange").is_true().then_some(name.as_str()),
            };
            let positions = positions_of(input.get("book").get("positions"));
            match decide_enforced_risk_opening(
                &mut state,
                &book::build(&legacy::legacy_auto_stop_book(input.get("book"))).unwrap(),
                &candidate,
                mode,
                input.get("autoStopLoss").is_true(),
                options,
                &positions,
                now(),
            ) {
                OpeningDecision::Refuse { reason, message } => object(vec![
                    ("kind", Wire::Str("refuse".into())),
                    ("reason", Wire::Str(reason_text(reason).into())),
                    ("message", message_wire(&message)),
                ]),
                OpeningDecision::Decision {
                    outcome,
                    worded,
                    candidate,
                    auto_stop,
                    auto_sized,
                } => {
                    let mut members = vec![
                        ("kind", Wire::Str("decision".into())),
                        ("outcome", Wire::of(&outcome)),
                        ("worded", worded_wire(worded)),
                        ("candidate", Wire::of(&candidate)),
                        ("autoSized", Wire::Bool(auto_sized)),
                    ];
                    if let Some(at) = auto_stop {
                        members.push(("autoStop", Wire::of(&AutoStopOpening::Price(at))));
                    }
                    object(members)
                }
            }
        }
        "web.autoStopWorded" => {
            let candidate: Candidate = input.get("candidate").read().unwrap();
            let mode: GateMode = input.get("gateMode").read().unwrap();
            let book = book::build(input.get("book")).unwrap();
            let outcome = safe_cex_enforced_risk::enforce_opening_risk(&book, &candidate, mode);
            let market = &book.ctx.market;
            let worded = auto_stop_wording(&outcome, market);
            object(vec![
                ("outcome", Wire::of(&auto_stop_worded(outcome, market))),
                ("worded", worded_wire(worded)),
            ])
        }
        "web.attachedStopVenues" => {
            let venue = input.get("venue").str().unwrap();
            object(vec![
                (
                    "attaches",
                    Wire::Bool(attaches_stop_on_resting(
                        venue,
                        input.get("conditional").is_true(),
                    )),
                ),
                ("heldBy", Wire::of(&attached_stop_held_by(venue))),
                ("cannotAmend", Wire::Bool(cannot_amend_stops(venue))),
                (
                    "drbPerp",
                    Wire::Bool(is_coinbase_drb_perp(
                        "coinbase",
                        input.get("symbol").str().unwrap(),
                    )),
                ),
            ])
        }
        "web.pastMaxLossAlone" => Wire::Bool(past_max_loss_alone(
            &book::build(input.get("book")).unwrap(),
            side_of(input.get("side")),
        )),
        "web.placementAmountOf" => placement_amount(input),
        "web.stopLots" => stop_lots(input),
        "web.maintainer"
        | "web.restingEntryStop"
        | "web.restingMaxLoss"
        | "web.maintainerBooks"
        | "web.blofinSlot"
        | "web.lateReplacement"
        | "web.gatheredStops"
        | "web.repeatedAdds"
        | "web.coinbase"
        | "web.coinbaseEntryStop" => Replay::new(input).run(),
        "web.closedTrade" | "web.savedMaxLoss" => {
            Replay::new(input).run_closed_trade(input.get("notes"))
        }
        "web.plannedStops" => planned_stops(input),
        _ => return None,
    })
}

/// One side as the host shows it: the synced planned stop and the two warnings, moved only by the effects.
#[derive(Default)]
struct ShownSide {
    planned: Option<f64>,
    held_warning: bool,
    latch_warning: bool,
}

/// The sides a case shows, in the oracle's order, which is not the keys' own.
fn planned_sides() -> Vec<SideKey> {
    [ACCOUNT, "other"]
        .into_iter()
        .flat_map(|account| [SYMBOL, "OTHER"].map(|symbol| (account, symbol)))
        .flat_map(|(account, symbol)| {
            [PositionSide::Long, PositionSide::Short]
                .map(|side| SideKey::new(account, symbol, side))
        })
        .collect()
}

/// The oracle's commands on the crate's tracker, with its effects applied as a host does. The filters the web's gate
/// runs before the rules are the host's, not the crate's: `opens_now`, `may_hold_fills` and `perp_markets` copy them so
/// the draws can hold such rows, and prove nothing about a real host. An account the mode does not enforce, and a
/// placement on a spot market, an option or an unknown market, are not drawn at all. It goes with the web's
/// TypeScript when the web gate moves to the crate (TEAL-657).
fn planned_stops(input: &Wire) -> Wire {
    let state = state_of(input);
    let mut tracker = PlannedStopTracker::new();
    let sides = planned_sides();
    let mut shown: BTreeMap<SideKey, ShownSide> = sides
        .iter()
        .map(|key| (key.clone(), ShownSide::default()))
        .collect();
    let step = |command: &Wire| {
        let key: SideKey = command.read().unwrap();
        let price = command.get("price").num().unwrap();
        let store = command.get("store");
        let orders = orders_of(store.get("orders"));
        let positions = positions_of(store.get("positions"));
        let loaded = |name: &str| store.get("loaded").get(name).is_true();
        let view = StoreView {
            exchange_name: command.get("venue").str().unwrap(),
            orders: &orders,
            positions: &positions,
            positions_loaded: loaded("positions"),
            balance_loaded: true,
            positions_cover: &|_| loaded("positionsComplete"),
            positions_requested_at: None,
            positions_undated: 0,
            private_live: true,
            // as the real host builds it (js/maintainer.rs)
            orders_loaded: store
                .get("loaded")
                .opt("orders")
                .is_none_or(|orders| orders.is_true()),
            orders_list_read: loaded("orders"),
            orders_stale: loaded("ordersStale"),
            positions_stale: loaded("positionsStale"),
            account_orders_read_at: None,
            orders_read: &|_| OrdersRead::Pending,
            market: None,
            amount_limits: AmountLimits::default(),
            live_book: None,
            remaining_native: &|_| None,
            count_may_be_low: false,
        };
        let mut result = Wire::Null;
        let mut warned = Vec::new();
        let alone = |effects: Vec<PlannedStopEffect>| -> Vec<(SideKey, PlannedStopEffect)> {
            effects
                .into_iter()
                .map(|effect| (key.clone(), effect))
                .collect()
        };
        let effects = match command.get("kind").str().unwrap() {
            "hold" => {
                let decision = decide_hold(
                    side_open(&view, &key.symbol, key.side.into()),
                    tracker.is_latched(&key)
                        || command.get("opening").arr().unwrap().iter().any(opens_now)
                        || command
                            .get("journals")
                            .arr()
                            .unwrap()
                            .iter()
                            .any(may_hold_fills),
                    command.get("onStopSide").is_true(),
                    price,
                );
                if decision == HoldDecision::Hold {
                    shown.get_mut(&key).unwrap().planned = Some(price);
                    tracker.note_stop_held(key.clone(), price).unwrap();
                }
                result = Wire::of(&decision);
                Vec::new()
            }
            "confirmed" => {
                tracker.note_bracket_confirmed(&key);
                Vec::new()
            }
            "clear" => {
                shown.get_mut(&key).unwrap().planned = None;
                alone(tracker.planned_stop_cleared(&key))
            }
            "latch" => {
                tracker.latch_unconfirmed_stop(key.clone(), command.get("sendId").str().unwrap());
                shown.get_mut(&key).unwrap().latch_warning = true;
                Vec::new()
            }
            "lose" => {
                shown.values_mut().for_each(|side| side.planned = None);
                Vec::new()
            }
            "forget" | "exempt" => tracker.forget_account(&key.account),
            "frame" => {
                planned_stops_frame(&mut tracker, &state, &view, command, &key.account, &shown)
            }
            "reconcile" => {
                let seen = command.get("observation").read::<PlannedStopObservation>();
                alone(tracker.reconcile(&key, &seen.unwrap()))
            }
            other => panic!("unknown command {other}"),
        };
        for (key, effect) in effects {
            let side = shown.get_mut(&key).expect("a drawn side");
            match effect {
                PlannedStopEffect::RetirePlannedStop => side.planned = None,
                PlannedStopEffect::WarnHeldNotPlaced { held } => {
                    side.held_warning = true;
                    warned.push(held);
                }
                PlannedStopEffect::DismissHeldWarning => side.held_warning = false,
                PlannedStopEffect::ReleaseLatch => side.latch_warning = false,
            }
        }
        warned.sort_by(f64::total_cmp);
        let latched: BTreeSet<SideKey> = [ACCOUNT, "other"]
            .into_iter()
            .flat_map(|account| {
                tracker
                    .latched_sides(account)
                    .into_iter()
                    .map(|(symbol, side)| SideKey {
                        account: account.to_string(),
                        symbol,
                        side,
                    })
            })
            .collect();
        let after = sides
            .iter()
            .map(|key| {
                let side = &shown[key];
                object(vec![
                    (
                        "planned",
                        side.planned.map_or(Wire::Null, |price| Wire::of(&price)),
                    ),
                    ("latched", Wire::Bool(latched.contains(key))),
                    ("heldWarning", Wire::Bool(side.held_warning)),
                    ("latchWarning", Wire::Bool(side.latch_warning)),
                ])
            })
            .collect();
        object(vec![
            ("result", result),
            ("warned", Wire::of(&warned)),
            ("sides", Wire::Arr(after)),
        ])
    };
    let commands = input.get("commands").arr().unwrap();
    Wire::Arr(commands.iter().map(step).collect())
}

/// The host's part of `sending`: a close-only send and a `resting:` row open nothing now.
fn opens_now(send: &Wire) -> bool {
    !send.get("closeOnly").is_true() && !send.get("sendId").str().unwrap().starts_with("resting:")
}

/// The host's part of `may_be_opening`: a journal of the symbol that is blind or has heard a fill.
fn may_hold_fills(journal: &Wire) -> bool {
    journal.get("baseline").num().is_err() || !journal.get("fills").arr().unwrap().is_empty()
}

fn sending_on(sends: &[Wire], key: &SideKey) -> bool {
    let entry = match key.side {
        PlannedStopSide::Long => OrderSide::Buy,
        PlannedStopSide::Short => OrderSide::Sell,
    };
    sends.iter().any(|send| {
        opens_now(send)
            && send.get("symbol").str().unwrap() == key.symbol
            && send.get("side").read::<OrderSide>().unwrap() == entry
    })
}

/// The markets a frame looks at: a symbol with none, a spot market and an option are skipped by the host.
fn perp_markets(command: &Wire) -> BTreeMap<String, Market> {
    let markets: Vec<Market> = command.get("store").get("markets").read().unwrap();
    markets
        .into_iter()
        .filter(|market| market.is_spot != Some(true) && market.option.is_none())
        .map(|market| (market.symbol.clone(), market))
        .collect()
}

/// TS: reconcileEnforcedRiskPlannedStops. One account's frame, over the sides the web looks at.
fn planned_stops_frame(
    tracker: &mut PlannedStopTracker,
    state: &AutoStopState,
    view: &StoreView<'_>,
    command: &Wire,
    account: &str,
    shown: &BTreeMap<SideKey, ShownSide>,
) -> Vec<(SideKey, PlannedStopEffect)> {
    let mut visited: BTreeSet<SideKey> = shown
        .iter()
        .filter(|(key, side)| key.account == account && side.planned.is_some())
        .map(|(key, _)| key.clone())
        .collect();
    let kept = [
        tracker.latched_sides(account),
        tracker.held_warned_sides(account),
    ];
    visited.extend(kept.into_iter().flatten().map(|(symbol, side)| SideKey {
        account: account.to_string(),
        symbol,
        side,
    }));
    let sends = command.get("sends").arr().unwrap();
    let states = command.get("stopStates").arr().unwrap();
    let markets = perp_markets(command);
    let mut effects = Vec::new();
    for key in visited {
        let Some(market) = markets.get(&key.symbol) else {
            continue;
        };
        let stop_state = states
            .iter()
            .find(|row| {
                row.get("symbol").str().unwrap() == key.symbol
                    && row.get("side").read::<PlannedStopSide>().unwrap() == key.side
            })
            .and_then(|row| row.maybe("stopState").unwrap());
        let seen = PlannedStopObservation {
            sending: sending_on(sends, &key),
            auto_stop: state.auto_stop_active_for_side(
                account,
                Some(market),
                view.exchange_name,
                key.side.into(),
            ),
            held_sends: sends
                .iter()
                .map(|send| send.get("sendId").str().unwrap().to_owned())
                .collect(),
            ..PlannedStopObservation::of_lists(view, state, &key, stop_state)
        };
        for effect in tracker.reconcile(&key, &seen) {
            effects.push((key.clone(), effect));
        }
    }
    effects
}

/// The lots of a sized stop (TEAL-1611).
fn stop_lots(input: &Wire) -> Wire {
    let number = |name: &str| input.get(name).num().unwrap();
    let lots = StopLots::listed(
        input.get("exchangeName").str().unwrap(),
        number("step"),
        AmountLimits {
            min: number("min"),
            max: number("max"),
        },
        input
            .opt("contractSize")
            .and_then(|size| size.maybe_number().unwrap()),
    );
    obj([
        ("step", Wire::Num(lots.step)),
        ("min", Wire::Num(lots.min)),
        ("max", Wire::Num(lots.max)),
    ])
}

fn placement_amount(input: &Wire) -> Wire {
    let row = input.get("order");
    let order: Order = row.read().unwrap();
    let native = row
        .get("extra")
        .opt("remainingNative")
        .and_then(|remaining| remaining.maybe_number().unwrap());
    let remaining_native = |_: &Order| native;
    let view = StoreView {
        exchange_name: "kraken",
        orders: &[],
        positions: &[],
        positions_loaded: true,
        balance_loaded: true,
        positions_cover: &|_| true,
        positions_requested_at: None,
        positions_undated: 0,
        private_live: true,
        orders_loaded: true,
        orders_list_read: true,
        orders_stale: false,
        positions_stale: false,
        account_orders_read_at: None,
        orders_read: &|_| OrdersRead::Pending,
        market: None,
        amount_limits: AmountLimits::default(),
        live_book: None,
        remaining_native: &remaining_native,
        count_may_be_low: false,
    };
    placement_amount_of(&view, &order, input.get("size").num().unwrap())
        .map_or(Wire::Null, Wire::Num)
}

/// Which of a pass's entry points a replay step calls.
enum Step {
    Plan,
    Next,
    Resolve(SendResult),
}

#[derive(Clone, Debug, PartialEq)]
enum Timer {
    Debounce,
    Recheck(String),
    Retry(String),
    /// A pass waiting on a pause, an orders read or a late answer goes on.
    Resume(String),
    PastLoss(String),
    /// The exchange's answer to a positions read.
    Answer(SideAsk, SidePosition),
    /// The oracle read the frozen record now.
    Note,
}

/// The store beside its rows, as an event of `web.closedTrade` or `web.restingMaxLoss` set it; `web.maintainer` never
/// changes it.
#[derive(Clone, Copy)]
struct Loads {
    positions: bool,
    positions_complete: bool,
    orders_stale: bool,
    positions_stale: bool,
    balance: bool,
    /// When the positions list was asked for; None until one is known.
    asked_at: Option<f64>,
    /// The positions tables that landed, none of which the web can date.
    tables: u64,
    live: bool,
}

/// The oracle's `ownTag`: Hyperliquid's tag is hex, and marks a stop that may be a resting entry's.
fn own_tag(venue: &str, id: &str) -> String {
    if venue == "hyperliquid" {
        let hex: String = id.bytes().map(|b| format!("{b:x}")).collect();
        format!("0x74736173{hex:0<24}")
    } else {
        format!("tsasl{id:x<16}")
    }
}

/// The web host's scheduling around `host/` as the oracle's fake clock runs it: a frame schedules the
/// account's round 250 ms later (`DEBOUNCE_MS`), which runs both sides of every symbol it holds; a
/// recheck schedules it again `delay + 100` ms after it is asked for, replacing an earlier one.
struct Replay {
    state: AutoStopState,
    maintainer: MaintainerState,
    exchange: String,
    side: PositionSide,
    market: Market,
    amount_limits: AmountLimits,
    spec: Wire,
    orders: Vec<Rc<Order>>,
    positions: Wire,
    orders_read_at: Option<f64>,
    echo: bool,
    /// False where a scene runs the follower alone.
    passes: bool,
    answers: VecDeque<Wire>,
    owner: String,
    lifetime: String,
    events: Vec<Wire>,
    end: f64,
    now: f64,
    timers: Vec<(f64, u64, Timer)>,
    seq: u64,
    sends: Vec<Wire>,
    warnings: Vec<Wire>,
    /// Whether the oracle's engine proves an orders read (`proves`).
    proves: bool,
    /// Passes waiting between two sends, by side, each with the answer it goes on with.
    waiting: BTreeMap<String, (SidePass, SendResult)>,
    /// Sides a round reached while their pass waited: another pass follows it (TS `rerun`).
    rerun: BTreeSet<String>,
    beside_take_profit: Vec<Wire>,
    loads: Loads,
    reads: VecDeque<Wire>,
    asks: Vec<Wire>,
    held: Vec<Wire>,
}

impl Replay {
    fn new(input: &Wire) -> Self {
        let mut state = state_of(input);
        state.set_auto_stop_owned_reader(false);
        let limits = input.get("market").get("limits").get("amount");
        Replay {
            state,
            maintainer: MaintainerState::default(),
            exchange: input.get("venue").str().unwrap().to_string(),
            side: side_of(input.get("side")),
            market: input.get("market").read().unwrap(),
            amount_limits: AmountLimits {
                min: limits.get("min").num().unwrap(),
                max: limits.get("max").num().unwrap(),
            },
            spec: input.get("spec").clone(),
            orders: Vec::new(),
            positions: Wire::Arr(Vec::new()),
            orders_read_at: None,
            echo: input.get("echo").is_true(),
            passes: input.opt("passes").is_none_or(Wire::is_true),
            answers: input
                .get("answers")
                .arr()
                .unwrap()
                .iter()
                .cloned()
                .collect(),
            owner: input.get("owner").str().unwrap().to_string(),
            lifetime: input.get("lifetime").str().unwrap().to_string(),
            events: input.get("events").arr().unwrap().to_vec(),
            end: input.get("end").num().unwrap(),
            now: 0.0,
            timers: Vec::new(),
            seq: 0,
            sends: Vec::new(),
            warnings: Vec::new(),
            proves: input.get("proves").is_true(),
            waiting: BTreeMap::new(),
            rerun: BTreeSet::new(),
            beside_take_profit: Vec::new(),
            loads: Loads {
                positions: true,
                positions_complete: true,
                orders_stale: false,
                positions_stale: false,
                balance: true,
                asked_at: None,
                tables: 0,
                live: true,
            },
            reads: input.opt("reads").map_or_else(VecDeque::new, |reads| {
                reads.arr().unwrap().iter().cloned().collect()
            }),
            asks: Vec::new(),
            held: Vec::new(),
        }
    }

    fn run(mut self) -> Wire {
        self.replay();
        object(vec![
            ("sends", Wire::Arr(self.sends)),
            ("warnings", Wire::Arr(self.warnings)),
            ("besideTakeProfit", Wire::Arr(self.beside_take_profit)),
        ])
    }

    /// `web.closedTrade`: the writes, the questions to the exchange and the frozen record at each note.
    fn run_closed_trade(mut self, notes: &Wire) -> Wire {
        for at in notes.arr().unwrap() {
            self.add_timer(at.num().unwrap(), Timer::Note);
        }
        self.replay();
        object(vec![
            ("sends", Wire::Arr(self.sends)),
            ("asks", Wire::Arr(self.asks)),
            ("held", Wire::Arr(self.held)),
        ])
    }

    fn replay(&mut self) {
        for event in std::mem::take(&mut self.events) {
            self.fire_until(event.get("at").num().unwrap());
            // the gate's leg record for an own market entry, written as the oracle's event drew it
            if let Some(leg) = event.opt("leg") {
                self.state.remember_own_auto_stop_leg(
                    ACCOUNT,
                    &self.exchange,
                    SYMBOL,
                    self.side,
                    leg.get("trigger").num().unwrap(),
                    leg.get("restless").is_true(),
                    T0 + self.now,
                );
            }
            // the group an own Orderly entry's send answered with, recorded as the gate records it
            if let Some(entries) = event.opt("entries") {
                let ids: Vec<String> = entries
                    .arr()
                    .unwrap()
                    .iter()
                    .map(|id| id.str().unwrap().to_string())
                    .collect();
                self.state
                    .remember_own_auto_stop_entries(&ids, ACCOUNT, T0 + self.now);
            }
            if let Some(sent) = event.opt("takeProfit") {
                let own = self.take_profit_sent(sent);
                self.beside_take_profit.push(own);
            }
            self.orders = orders_of(event.get("orders"));
            self.positions = event.get("positions").clone();
            self.orders_read_at = event.opt("ordersReadAt").map(|at| at.num().unwrap());
            if let Wire::Obj(spec) = &mut self.spec {
                for (from, to) in [("balance", "adjustedBalance"), ("pending", "extraEntries")] {
                    if let Some(value) = event.opt(from) {
                        spec.insert(to.into(), value.clone());
                    }
                }
            }
            if let Some(store) = event.opt("store") {
                if event.get("kind").str().unwrap() == "rebuild" {
                    let known = self.state.trade_memory();
                    self.state.take_on_trades(&known);
                }
                self.load(store);
                // the records held when the web asked for its first list are here before any list
                if event.get("at").num().unwrap() == 0.0 && self.loads.asked_at > Some(T0) {
                    let positions = std::mem::replace(&mut self.loads.positions, false);
                    self.follow();
                    self.loads.positions = positions;
                }
                self.follow();
            } else {
                self.loads.positions_complete = !event.opt("incomplete").is_some_and(Wire::is_true);
                self.loads.orders_stale = event.opt("stale").is_some_and(Wire::is_true);
            }
            self.schedule();
        }
        self.fire_until(self.end);
    }

    fn load(&mut self, store: &Wire) {
        let loaded = store.get("loaded");
        self.loads = Loads {
            positions: loaded.get("positions").is_true(),
            positions_complete: loaded.get("positionsComplete").is_true(),
            orders_stale: loaded.get("ordersStale").is_true(),
            positions_stale: loaded.get("positionsStale").is_true(),
            balance: loaded.get("balance").is_true(),
            asked_at: Some(T0 + store.get("askedAt").num().unwrap()),
            tables: store.get("table").num().unwrap() as u64,
            live: store.get("live").is_true(),
        };
        if let Wire::Obj(members) = &mut self.spec {
            members.insert("adjustedBalance".into(), store.get("balance").clone());
            members.insert("positionsLoaded".into(), loaded.get("positions").clone());
            for (from, to) in [("ctx", "ctx"), ("reference", "referencePrice")] {
                if let Some(value) = store.opt(from) {
                    members.insert(to.into(), value.clone());
                }
            }
        }
    }

    /// TS: followClosed, on a frame.
    fn follow(&mut self) {
        let positions = positions_of(&self.positions);
        let view = TradesView {
            positions: &positions,
            positions_loaded: self.loads.positions,
            positions_cover: &|_| self.loads.positions_complete,
            positions_stale: self.loads.positions_stale,
            balance_loaded: self.loads.balance,
            live: lists_live(
                self.loads.live,
                self.loads.orders_stale,
                self.loads.positions_stale,
            ),
            positions_requested_at: self.loads.asked_at,
            positions_undated: self.loads.tables,
            has_market: &|symbol| symbol == SYMBOL,
        };
        let now = T0 + self.now;
        if self.state.follow_closed_trades(ACCOUNT, None, &view, now) {
            self.schedule();
        }
        self.ask();
    }

    fn ask(&mut self) {
        for ask in self.state.take_side_asks(ACCOUNT, T0 + self.now) {
            self.asks.push(Wire::Num(self.now));
            let Some(read) = self.reads.pop_front() else {
                continue;
            };
            let answer = match read.get("answer").str().unwrap() {
                "flat" => SidePosition::Flat,
                "open" => SidePosition::Open,
                "unlisted" => SidePosition::Unlisted,
                _ => continue,
            };
            let due = self.now + read.get("delay").num().unwrap();
            self.add_timer(due, Timer::Answer(ask, answer));
        }
    }

    /// A whole take profit sent from Tealstreet, as the web's order entry notes it before and after.
    fn take_profit_sent(&mut self, sent: &Wire) -> Wire {
        let now = T0 + self.now;
        let own = self.state.own_stop_beside_new_take_profit(
            ACCOUNT,
            &self.exchange,
            &orders_of(sent.get("before")),
            SYMBOL,
            self.side,
            (
                sent.get("amount").num().unwrap(),
                sent.get("close").is_true(),
            ),
            now,
        );
        if let (Some(own), Some(answered)) = (&own, sent.opt("answered")) {
            let ids: Vec<String> = answered
                .arr()
                .unwrap()
                .iter()
                .map(|id| id.str().unwrap().to_owned())
                .collect();
            self.state
                .note_own_stop_placed_again(ACCOUNT, &self.exchange, own, &ids, now);
        }
        id_or_null(own)
    }

    fn add_timer(&mut self, due: f64, timer: Timer) {
        self.seq += 1;
        self.timers.push((due, self.seq, timer));
    }

    /// TS: scheduleAutoStopMaintenance, with the account's round already scheduled or not.
    fn schedule(&mut self) {
        if self.passes
            && !self
                .timers
                .iter()
                .any(|(_, _, timer)| *timer == Timer::Debounce)
        {
            self.add_timer(self.now + 250.0, Timer::Debounce);
        }
    }

    fn fire_until(&mut self, limit: f64) {
        loop {
            let next = self
                .timers
                .iter()
                .enumerate()
                .filter(|(_, (due, _, _))| *due <= limit)
                .min_by(|(_, a), (_, b)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
                .map(|(index, _)| index);
            let Some(index) = next else { break };
            let (due, _, timer) = self.timers.remove(index);
            self.now = due;
            match timer {
                Timer::Debounce => self.round(),
                Timer::Recheck(_) | Timer::Retry(_) | Timer::PastLoss(_) => self.schedule(),
                Timer::Resume(k) => {
                    let (mut pass, result) = self.waiting.remove(&k).expect("a waiting pass");
                    let step = self.step(&mut pass, Step::Resolve(result));
                    self.finish_all(VecDeque::from([(k, pass, step)]));
                }
                Timer::Answer(ask, answer) => {
                    if self.state.note_side_answer(ACCOUNT, &ask, answer) {
                        self.schedule();
                    }
                }
                Timer::Note => self.held.push(object(vec![
                    ("at", Wire::Num(self.now)),
                    (
                        "frozen",
                        Wire::from_json(self.state.frozen().clone()).unwrap(),
                    ),
                ])),
            }
        }
        self.now = limit;
    }

    fn view_book(&self) -> safe_cex_enforced_risk::types::Book {
        let mut spec = self.spec.clone();
        if let Wire::Obj(members) = &mut spec {
            let orders: Vec<Order> = self.orders.iter().map(|o| (**o).clone()).collect();
            members.insert("orders".into(), Wire::of(&orders));
            members.insert("positions".into(), self.positions.clone());
        }
        book::build(&spec).unwrap()
    }

    /// The account round, then every side's pass. TS starts them all at once and each awaits its imports before
    /// its first send, so every side plans before any sends; after that they alternate at each send.
    fn round(&mut self) {
        let positions = positions_of(&self.positions);
        let live = self.view_book();
        let symbols = self.maintainer.begin_account_round(
            &mut self.state,
            ACCOUNT,
            &self.exchange,
            &self.orders,
            &positions,
            self.loads.positions,
            &|_| self.loads.positions_complete,
            true,
            self.loads.orders_stale,
            self.loads.positions_stale,
            &|symbol, side| opening_on_its_way(&live, symbol, side),
            T0 + self.now,
        );
        self.drain_events();
        let mut planned = Vec::new();
        for symbol in symbols {
            for name in ["long", "short"] {
                let k = format!("{}\u{0}{ACCOUNT}\u{0}{symbol}\u{0}{name}", self.owner);
                if self.waiting.contains_key(&k) {
                    self.rerun.insert(k);
                    continue;
                }
                let mut pass = self.pass_on(&k);
                let step = self.step(&mut pass, Step::Plan);
                planned.push((k, pass, step));
            }
        }
        let mut pending = VecDeque::new();
        for (k, mut pass, step) in planned {
            let step = step.or_else(|| self.step(&mut pass, Step::Next));
            pending.push_back((k, pass, step));
        }
        self.finish_all(pending);
    }

    fn pass_on(&self, k: &str) -> SidePass {
        let parts: Vec<&str> = k.split('\u{0}').collect();
        let side = if parts[3] == "long" {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        let m = format!("{}\u{0}{k}", self.lifetime);
        SidePass::new(ACCOUNT, parts[2], side, k, &m)
    }

    /// Runs each pass to its end or its next wait, alternating at each send.
    fn finish_all(&mut self, mut pending: VecDeque<(String, SidePass, Option<PassStep>)>) {
        while let Some((k, mut pass, step)) = pending.pop_front() {
            let Some(PassStep::Send(action)) = step else {
                if self.rerun.remove(&k) {
                    let mut pass = self.pass_on(&k);
                    let step = self
                        .step(&mut pass, Step::Plan)
                        .or_else(|| self.step(&mut pass, Step::Next));
                    pending.push_back((k, pass, step));
                }
                continue;
            };
            let done = SendResult::Done { ids: Vec::new() };
            let (result, wait) = match action {
                Action::Pause { delay_ms } => (done, Some(delay_ms)),
                // the web polls the read it asked for every 50 ms
                Action::ReadOrders { .. } if self.proves => (done, Some(50.0)),
                _ => self.answer(&action),
            };
            if let Some(delay) = wait {
                self.waiting.insert(k.clone(), (pass, result));
                self.add_timer(self.now + delay, Timer::Resume(k));
                continue;
            }
            let step = self.step(&mut pass, Step::Resolve(result));
            pending.push_back((k, pass, step));
        }
    }

    fn step(&mut self, pass: &mut SidePass, step: Step) -> Option<PassStep> {
        let book = self.view_book();
        let positions = positions_of(&self.positions);
        let remaining_native = |_: &Order| None;
        let mut ctx = PassContext {
            pricing: &CorePricing,
            maintainer: &mut self.maintainer,
            state: &mut self.state,
            view: StoreView {
                exchange_name: &self.exchange,
                orders: &self.orders,
                positions: &positions,
                positions_loaded: self.loads.positions,
                balance_loaded: self.loads.balance,
                positions_cover: &|_| self.loads.positions_complete,
                positions_requested_at: self.loads.asked_at,
                positions_undated: self.loads.tables,
                private_live: self.loads.live,
                orders_loaded: true,
                orders_list_read: true,
                orders_stale: self.loads.orders_stale,
                positions_stale: self.loads.positions_stale,
                account_orders_read_at: self.orders_read_at,
                orders_read: &|_| OrdersRead::Pending,
                market: Some(&self.market),
                amount_limits: self.amount_limits,
                live_book: Some(&book),
                remaining_native: &remaining_native,
                count_may_be_low: false,
            },
            settings_current: true,
            now: T0 + self.now,
        };
        let step = match step {
            Step::Plan => pass.plan(&mut ctx),
            Step::Next => Some(pass.next(&mut ctx)),
            Step::Resolve(result) => Some(pass.resolve(&mut ctx, result)),
        };
        self.drain_events();
        self.ask();
        step
    }

    fn drain_events(&mut self) {
        for event in self.maintainer.take_events() {
            match event {
                Event::Warn { message, .. } => self.warnings.push(object(vec![
                    ("at", Wire::Num(self.now)),
                    ("message", message_wire(&message)),
                ])),
                Event::RecheckAfter { k, delay_ms } => {
                    let due = self.now + delay_ms + 100.0;
                    let recheck = Timer::Recheck(k);
                    let sooner =
                        |(at, _, timer): &(f64, u64, Timer)| *timer == recheck && *at <= due;
                    if !self.timers.iter().any(sooner) {
                        self.timers.retain(|(_, _, timer)| *timer != recheck);
                        self.add_timer(due, recheck);
                    }
                }
                Event::RetryAfter { k, delay_ms } => {
                    let due = self.now + delay_ms + 100.0;
                    let retry = Timer::Retry(k);
                    let sooner = |(at, _, timer): &(f64, u64, Timer)| *timer == retry && *at <= due;
                    if !self.timers.iter().any(sooner) {
                        self.timers.retain(|(_, _, timer)| *timer != retry);
                        self.add_timer(due, retry);
                    }
                }
                Event::CancelRetry { k } => self
                    .timers
                    .retain(|(_, _, timer)| *timer != Timer::Retry(k.clone())),
                Event::CheckPastLossAfter { k, delay_ms } => {
                    self.add_timer(self.now + delay_ms, Timer::PastLoss(k));
                }
                Event::CancelPastLossCheck { k } => self
                    .timers
                    .retain(|(_, _, timer)| *timer != Timer::PastLoss(k.clone())),
                Event::PassAgain { k } => {
                    self.rerun.insert(k);
                }
                Event::ClearWarning { .. }
                | Event::Record(_)
                | Event::NearLiquidation { .. }
                | Event::ReadOrders { .. }
                | Event::FirstStopUnproven { .. }
                | Event::JudgedPending { .. } => {}
            }
        }
    }

    /// The oracle's venue: the answers it drew, in order, and its echo of each landed write; with how late one came.
    fn answer(&mut self, action: &Action) -> (SendResult, Option<f64>) {
        // nor has the oracle's engine a positions read: a flat side stays unproven there (TEAL-1571)
        if matches!(
            action,
            Action::ReadOrders { .. } | Action::ReadPosition { .. }
        ) {
            return (unread(), None);
        }
        let (kind, ids, price, amount) = match action {
            Action::Amend {
                order,
                price,
                amount,
            } => ("amend", vec![order.id.clone()], *price, *amount),
            Action::PlaceStop { price, amount, .. } => {
                ("place", Vec::new(), Some(*price), Some(*amount))
            }
            Action::Cancel { orders } => (
                "cancel",
                orders.iter().map(|o| o.id.clone()).collect(),
                None,
                None,
            ),
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                unreachable!("no venue write")
            }
        };
        let mut send = vec![
            ("at", Wire::Num(self.now)),
            ("kind", Wire::Str(kind.into())),
            (
                "ids",
                Wire::Arr(ids.iter().cloned().map(Wire::Str).collect()),
            ),
        ];
        if let Some(price) = price {
            send.push(("price", Wire::Num(price)));
        }
        if let Some(amount) = amount {
            send.push(("amount", Wire::Num(amount)));
        }
        self.sends.push(object(send));
        let answer = self
            .answers
            .pop_front()
            .unwrap_or(Wire::Obj(BTreeMap::new()));
        let late = answer.opt("delay").map(|ms| ms.num().unwrap());
        if let Some(error) = answer.opt("error") {
            let failed = SendResult::Failed {
                message: error.str().unwrap().to_string(),
                may_have_taken_effect: answer.get("outcome").str().unwrap() == "unknown",
                fields: FailureFields {
                    venue_code: answer
                        .opt("venueCode")
                        .map(|code| code.str().unwrap().to_owned()),
                    ..Default::default()
                },
            };
            return (failed, late);
        }
        let placed: Vec<String> = answer
            .opt("ids")
            .map(|ids| {
                ids.arr()
                    .unwrap()
                    .iter()
                    .map(|id| id.str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default();
        if self.echo {
            self.echoed(action, &placed);
        }
        (SendResult::Done { ids: placed }, late)
    }

    fn echoed(&mut self, action: &Action, placed: &[String]) {
        match action {
            Action::Amend {
                order,
                price,
                amount,
            } => {
                for row in &mut self.orders {
                    if row.id == order.id {
                        let mut moved = (**row).clone();
                        if let Some(price) = price {
                            moved.price = *price;
                        }
                        if let Some(amount) = amount {
                            moved.amount = *amount;
                            moved.remaining = *amount;
                        }
                        *row = Rc::new(moved);
                    }
                }
            }
            Action::Cancel { orders } => self
                .orders
                .retain(|row| !orders.iter().any(|o| o.id == row.id)),
            Action::PlaceStop {
                side,
                price,
                amount,
                ..
            } => {
                if let Some(id) = placed.first() {
                    let mut stop: Order = Wire::from_json(serde_json::json!({
                        "id": stop_row_id(&self.exchange, id), "status": "open", "symbol": SYMBOL, "type": "stop_market",
                        "side": side, "price": price, "amount": amount, "filled": 0, "remaining": amount,
                        "reduceOnly": true, "lastUpdate": 0,
                    })).unwrap()
                    .read().unwrap();
                    stop.client_order_id = Some(own_tag(&self.exchange, id));
                    self.orders.push(Rc::new(stop));
                }
            }
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {}
        }
    }
}

/// One oracle run's cases, checked through `host/`.
struct Checked {
    cases: BTreeMap<String, usize>,
    failures: BTreeMap<String, Vec<(f64, String)>>,
    unknown: Vec<String>,
    /// What `web.attachedStop` answered and `web.restingEntryStop` warned, by venue, and what
    /// `web.coinbase` and `web.plannedStops` did.
    reached: BTreeSet<String>,
}

/// The two sides' warnings of one instant in a fixed order: on Coinbase, Bitrue and Hyperliquid the web's flat side waits once more
/// before it warns (`clearLeftoverStops`), so its long and short can swap.
fn warnings_by_time(output: &Wire) -> Wire {
    let Wire::Obj(fields) = output else {
        return output.clone();
    };
    let mut fields = fields.clone();
    if let Some(Wire::Arr(warnings)) = fields.get_mut("warnings") {
        warnings.sort_by(|a, b| {
            let (at, text) = (
                |w: &Wire| w.get("at").num().unwrap(),
                |w: &Wire| w.to_json().to_string(),
            );
            at(a).total_cmp(&at(b)).then_with(|| text(a).cmp(&text(b)))
        });
    }
    Wire::Obj(fields)
}

/// The changes of a resting entry the web moved its stop for in one `web.restingMaxLoss` case.
fn resting_moves(input: &Wire, expected: &Wire) -> BTreeSet<String> {
    let at = |row: &Wire| row.get("at").num().unwrap();
    let events = input.get("events").arr().unwrap();
    let sends = expected.get("sends").arr().unwrap().iter();
    sends
        .filter(|send| send.get("kind").str().unwrap() == "amend")
        .filter_map(|send| events.iter().rev().find(|event| at(event) < at(send)))
        .map(|event| event.get("kind").str().unwrap().to_owned())
        .collect()
}

/// What `web.plannedStops` must reach: every answer to a placement, and every effect of a real frame by each kind of
/// evidence that causes it.
const PLANNED_REACHED: [&str; 17] = [
    "hold: send",
    "hold: hold",
    "hold: refuseWrongSide",
    "hold: refusePrice",
    "frame: retired on full cover",
    "frame: retired as the trade ended",
    "frame: warned of a held stop",
    "frame: warned with no readable budget",
    "frame: auto stop kept the warning back",
    "frame: warning gone on cover",
    "frame: warning gone on a loss stop shown",
    "frame: warning gone as the trade ended",
    "frame: latch released on cover",
    "frame: latch released on an out-of-date list",
    "frame: latch released on a flat side",
    "frame: an unknown market kept its latch",
    "frame: a spot or option market kept its latch",
];

/// Which of `PLANNED_REACHED` the web did in one case, read from its commands and what each changed on screen.
fn planned_reached(input: &Wire, expected: &Wire) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    let auto_stop = input
        .get("mode")
        .opt("autoStopLoss")
        .is_some_and(Wire::is_true);
    let commands = input.get("commands").arr().unwrap();
    let steps = expected.arr().unwrap();
    let sides = planned_sides();
    // the sides whose stop the account's last command held here
    let mut just_held = BTreeSet::new();
    for (index, (command, step)) in commands.iter().zip(steps).enumerate() {
        let key: SideKey = command.read().unwrap();
        let kind = command.get("kind").str().unwrap();
        let was_held = std::mem::take(&mut just_held);
        if kind == "hold" {
            let result = step.get("result").str().unwrap();
            reached.insert(format!("hold: {result}"));
            if result == "hold" {
                just_held.insert(key);
            }
            continue;
        }
        if kind != "frame" || index == 0 {
            continue;
        }
        let store = command.get("store");
        let loaded = |name: &str| store.get("loaded").get(name).is_true();
        let positions_current = loaded("positions") && !loaded("positionsStale");
        let budget_counts = loaded("orders") && !loaded("ordersStale");
        let positions = positions_of(store.get("positions"));
        let markets = perp_markets(command);
        let before = steps[index - 1].get("sides").arr().unwrap();
        let after = step.get("sides").arr().unwrap();
        for ((side, was), now) in sides.iter().zip(before).zip(after) {
            if side.account != key.account {
                continue;
            }
            let shown = positions.iter().map(|row| &row.position).any(|row| {
                row.symbol == side.symbol
                    && row.side == PositionSide::from(side.side)
                    && row.contracts > 0.0
            });
            let stop_state = command
                .get("stopStates")
                .arr()
                .unwrap()
                .iter()
                .find(|row| {
                    row.get("symbol").str().unwrap() == side.symbol
                        && row.get("side").read::<PlannedStopSide>().unwrap() == side.side
                })
                .and_then(|row| row.maybe::<StopState>("stopState").unwrap());
            let on = |row: &Wire, name: &str| row.get(name).is_true();
            let gone = |name: &str| on(was, name) && !on(now, name);
            let mut reach = |what: &str| reached.insert(format!("frame: {what}"));
            if was.get("planned").num().is_ok() && now.get("planned").num().is_err() {
                reach(if shown {
                    "retired on full cover"
                } else {
                    "retired as the trade ended"
                });
            }
            if !on(was, "heldWarning") && on(now, "heldWarning") {
                reach("warned of a held stop");
                if stop_state.is_none() {
                    reach("warned with no readable budget");
                }
            }
            if gone("heldWarning") {
                reach(match (shown, stop_state.is_some() && budget_counts) {
                    (false, _) => "warning gone as the trade ended",
                    (true, true) => "warning gone on cover",
                    (true, false) => "warning gone on a loss stop shown",
                });
            }
            if gone("latched") {
                reach(match (shown, positions_current) {
                    (false, _) => "latch released on a flat side",
                    (true, true) => "latch released on cover",
                    (true, false) => "latch released on an out-of-date list",
                });
            }
            // a flat side with no send left: a perpetual's latch would go
            let row = |row: &&HostPosition| {
                row.position.symbol == side.symbol
                    && row.position.side == PositionSide::from(side.side)
            };
            let flat = positions_current
                && loaded("positionsComplete")
                && positions
                    .iter()
                    .filter(row)
                    .all(|row| row.position.contracts == 0.0)
                && command.get("sends").arr().unwrap().is_empty();
            if flat
                && !markets.contains_key(&side.symbol)
                && on(was, "latched")
                && on(now, "latched")
            {
                let listed = store.get("markets").arr().unwrap();
                let known = |row: &Wire| row.get("symbol").str().unwrap() == side.symbol;
                reach(if listed.iter().any(known) {
                    "a spot or option market kept its latch"
                } else {
                    "an unknown market kept its latch"
                });
            }
            let uncovered = matches!(stop_state, Some(StopState::None | StopState::Partially));
            let would_warn = was_held.contains(side)
                && markets.contains_key(&side.symbol)
                && shown
                && positions_current
                && uncovered
                && budget_counts
                && !sending_on(command.get("sends").arr().unwrap(), side);
            let supported = matches!(
                auto_stop_venue_support(command.get("venue").str().unwrap()),
                AutoStopVenueSupport::Supported { .. }
            );
            if would_warn && auto_stop && supported && step.get("warned").arr().unwrap().is_empty()
            {
                reach("auto stop kept the warning back");
            }
        }
    }
    reached
}

/// What the web did in one `web.coinbase` case: each kind of write, and the short keys of its warnings.
fn coinbase_reached(input: &Wire, expected: &Wire) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    let sends = expected.get("sends").arr().unwrap();
    let events = input.get("events").arr().unwrap();
    let at = |row: &Wire| row.get("at").num().unwrap();
    let kind = |row: &Wire| row.get("kind").str().unwrap().to_owned();
    let ids = |row: &Wire| row.get("ids").to_json().to_string();
    for (index, send) in sends.iter().enumerate() {
        if kind(send) == "amend" {
            reached.insert("amend".into());
        }
        let shown = events.iter().rev().find(|event| at(event) < at(send));
        let next = sends.get(index + 1);
        let flat = shown.is_some_and(|event| {
            let rows = event.get("positions").arr().unwrap();
            rows.iter()
                .all(|row| row.get("contracts").num().unwrap() == 0.0)
        });
        if kind(send) == "cancel" && flat {
            reached.insert("clear".into());
        }
        // a new stop and at once the old one's cancel: its price or its size is what changed
        if let Some(cancel) = next.filter(|next| kind(next) == "cancel" && at(next) == at(send))
            && kind(send) == "place"
            && let Some(event) = shown
            && let Some(old) = event.get("orders").arr().unwrap().iter().find(|o| {
                cancel.get("ids").arr().unwrap()[0].str().unwrap() == o.get("id").str().unwrap()
            })
        {
            let changed =
                |name: &str| old.get(name).num().unwrap() != send.get(name).num().unwrap();
            if changed("price") {
                reached.insert("move".into());
            }
            if changed("amount") {
                reached.insert("shrink".into());
            }
        }
        // the old stop's second cancel, the orders read, then the new stop's cancel
        if index > 0
            && kind(send) == "cancel"
            && ids(&sends[index - 1]) == ids(send)
            && at(send) - at(&sends[index - 1]) == 1_000.0
            && next.is_some_and(|next| {
                kind(next) == "cancel" && ids(next) != ids(send) && at(next) - at(send) == 50.0
            })
        {
            reached.insert("take back".into());
        }
    }
    for warning in expected.get("warnings").arr().unwrap() {
        if let Some(key) = warning.get("message").opt("key") {
            let key = key.str().unwrap();
            reached.insert(
                key.strip_prefix("trade.enforced-risk-runtime-")
                    .unwrap_or(key)
                    .to_owned(),
            );
        }
    }
    reached
}

/// A case that takes longer is named in the log with its time, never its values: the log is public.
const SLOW_CASE: Duration = Duration::from_secs(15);

/// Runs the web oracle with `env` and every printed case through `run`. Its stderr goes to a file beside the
/// report, never to the log: CI runs this in a public mirror's job and the oracle is private NX code.
fn check_oracle(label: &str, env: &[(&str, &str)]) -> Checked {
    let nx_root = std::env::var_os("ENFORCED_RISK_NX_ROOT").expect(
        "ENFORCED_RISK_NX_ROOT must name an NX checkout with node_modules and apps/web: host/'s oracle is the web TS",
    );
    let web = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("parity/web");
    let stderr = report_path(label, "oracle-stderr");
    let mut oracle = Command::new("node");
    oracle
        .args(["--import", "tsx", "--import"])
        .arg(web.join("loader.ts"))
        .arg(web.join("oracle.ts"))
        .current_dir(&nx_root)
        .env("ENFORCED_RISK_NX_ROOT", &nx_root)
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&stderr).expect("oracle stderr file"));
    for (key, value) in env {
        oracle.env(key, value);
    }
    let mut oracle = oracle
        .spawn()
        .expect("node runs the web oracle from the NX root (yarn install there first)");
    let lines = BufReader::new(oracle.stdout.take().expect("oracle stdout"));

    let mut checked = Checked {
        cases: BTreeMap::new(),
        failures: BTreeMap::new(),
        unknown: Vec::new(),
        reached: BTreeSet::new(),
    };
    let mut lines = lines.lines();
    loop {
        let asked = Instant::now();
        let Some(line) = lines.next() else { break };
        let web = asked.elapsed();
        let line = line.expect("oracle line");
        let case = Wire::from_json(serde_json::from_str(&line).expect("oracle JSON")).unwrap();
        let family = case.get("family").str().unwrap().to_string();
        let id = case.get("id").num().unwrap();
        let input = case.get("input");
        let expected = case.get("output");
        *checked.cases.entry(family.clone()).or_default() += 1;
        if family == "web.attachedStop" && expected.opt("$error").is_none() {
            let answer = expected
                .opt("reason")
                .unwrap_or(expected.get("kind"))
                .str()
                .unwrap();
            let venue = input.get("exchangeName").str().unwrap();
            checked.reached.insert(format!("{venue} {answer}"));
        }
        if family == "web.restingEntryStop" && expected.opt("$error").is_none() {
            let venue = input.get("venue").str().unwrap();
            let warnings = expected.get("warnings").to_json().to_string();
            for (said, text) in [
                (
                    "left alone",
                    messages::auto_attached_move_unsupported().text,
                ),
                ("refused", "amend refused".into()),
            ] {
                if warnings.contains(&text) {
                    checked.reached.insert(format!("{venue} {said}"));
                }
            }
        }
        if family == "web.restingMaxLoss" && expected.opt("$error").is_none() {
            checked.reached.extend(resting_moves(input, expected));
        }
        if family == "web.coinbase" && expected.opt("$error").is_none() {
            checked.reached.extend(coinbase_reached(input, expected));
        }
        if family == "web.plannedStops" && expected.opt("$error").is_none() {
            checked.reached.extend(planned_reached(input, expected));
        }
        let started = Instant::now();
        let found = if expected.opt("$error").is_some() {
            Some(format!(
                "the web oracle threw: {}",
                expected.get("$error").to_json()
            ))
        } else {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&family, input))) {
                Ok(None) => {
                    if !checked.unknown.contains(&family) {
                        checked.unknown.push(family.clone());
                    }
                    continue;
                }
                Ok(Some(actual))
                    if family.starts_with("web.coinbase") || family == "web.restingEntryStop" =>
                {
                    let actual = warnings_by_time(&actual);
                    diff(&warnings_by_time(expected), &actual, "output")
                        .map(|found| format!("{found}\n  rust: {}", actual.to_json()))
                }
                Ok(Some(actual)) => diff(expected, &actual, "output")
                    .map(|found| format!("{found}\n  rust: {}", actual.to_json())),
                Err(panic) => Some(format!("panicked: {}", panic_text(&panic))),
            }
        };
        let rust = started.elapsed();
        if web + rust > SLOW_CASE {
            // past libtest's capture: the time cap kills a test before its captured output is shown
            let said = format!(
                "slow case {family}#{id}: web {:.1} s, Rust {:.1} s\n",
                web.as_secs_f64(),
                rust.as_secs_f64()
            );
            let _ = std::io::stderr().write_all(said.as_bytes());
        }
        if let Some(found) = found {
            let detail = format!("{family}#{id}: {found}\n  input: {}", input.to_json());
            checked
                .failures
                .entry(family)
                .or_default()
                .push((id, detail));
        }
    }
    let status = oracle.wait().expect("oracle exit");
    assert!(
        status.success(),
        "{label}: the web oracle failed ({status}); its stderr is in {}",
        stderr.display()
    );
    checked
}

fn report_path(label: &str, kind: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("enforced-risk-web-parity");
    std::fs::create_dir_all(&dir).expect("report directory");
    dir.join(format!("{label}.{kind}.txt"))
}

/// Where a case first differs and how, without the values: CI's log is public, and a value can be an order's
/// size or an error the private web modules threw.
fn first_difference(found: &str) -> String {
    let (place, detail) = found.split_once(": ").unwrap_or((found, ""));
    if place == "the web oracle threw" || place == "panicked" {
        let side = if place == "panicked" { "Rust" } else { "web" };
        return format!("{side} threw");
    }
    let kind = if let Some(lengths) = detail.strip_prefix("length ") {
        let longer = lengths
            .split_once(" != ")
            .and_then(|(web, rust)| Some(rust.parse::<usize>().ok()? > web.parse::<usize>().ok()?));
        match longer {
            Some(true) => "Rust has more",
            Some(false) => "Rust has fewer",
            None => "different length",
        }
    } else if detail.starts_with("unexpected in Rust") {
        "only in Rust"
    } else if detail.ends_with(", missing in Rust") {
        "missing in Rust"
    } else {
        "different value"
    };
    format!("{place}: {kind}")
}

/// One count line per family, then one line per divergent case.
fn summary_of(checked: &Checked) -> String {
    let mut lines = Vec::new();
    for (family, list) in &checked.failures {
        lines.push(format!(
            "{family}: {} of {} cases differ",
            list.len(),
            checked.cases[family]
        ));
        for (id, detail) in list {
            let first = detail.lines().next().unwrap_or_default();
            let found = first
                .strip_prefix(&format!("{family}#{id}: "))
                .unwrap_or(first);
            lines.push(format!("  {family}#{id} {}", first_difference(found)));
        }
    }
    lines.join("\n")
}

/// Fails on any divergence. The full cases go to a report file; the panic lists each
/// one's first difference, never its values.
fn assert_agrees(label: &str, checked: &Checked) {
    assert!(
        checked.unknown.is_empty(),
        "{label}: families the oracle prints but Rust does not run: {:?}",
        checked.unknown
    );
    let path = report_path(label, "divergent");
    if checked.failures.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let report: Vec<&str> = checked
        .failures
        .values()
        .flatten()
        .map(|(_, detail)| detail.as_str())
        .collect();
    std::fs::write(&path, report.join("\n")).expect("divergence report");
    panic!(
        "{}\nevery divergent case is in {}",
        summary_of(checked),
        path.display()
    );
}

/// One family (or one shard of it) through `host/`. Ignored, not skipped: a run without the NX checkout
/// reports it as not run rather than passing. nx-integration.yml runs them with `--include-ignored`.
fn check_family(family: &str, part: Option<(usize, usize)>) {
    let label = match part {
        Some((k, n)) => format!("{family}-{k}of{n}"),
        None => family.to_string(),
    };
    let shard = part.map(|(k, n)| format!("{k}/{n}"));
    let mut env = vec![("ENFORCED_RISK_PARITY_ONLY", family)];
    if let Some(shard) = &shard {
        env.push(("ENFORCED_RISK_PARITY_SHARD", shard));
    }
    let checked = check_oracle(&label, &env);
    let printed: Vec<&String> = checked.cases.keys().collect();
    assert_eq!(
        printed,
        [family],
        "{label}: the oracle printed other families"
    );
    eprintln!(
        "enforced-risk NX parity {label}: {} cases",
        checked.cases[family]
    );
    if family == "web.attachedStop" {
        // the stop named, another reason given, and a decision by the gate, on every venue (TEAL-1004)
        for venue in [
            "hyperliquid",
            "bitrue",
            "lighter",
            "mexc",
            "bitunix",
            "blofin",
            "kucoin",
        ] {
            let named = match venue {
                "hyperliquid" | "bitrue" | "lighter" => "attachedStop",
                _ => "attachedStopUnread",
            };
            for answer in [named, "pastMaxLoss", "decision"] {
                let wanted = format!("{venue} {answer}");
                assert!(
                    checked.reached.contains(&wanted),
                    "the draws no longer reach {wanted}: {:?}",
                    checked.reached
                );
            }
        }
    }
    if family == "web.restingEntryStop" {
        for wanted in [
            "hyperliquid left alone",
            "kucoin left alone",
            "bitrue left alone",
            "bybit refused",
            "blofin refused",
        ] {
            assert!(
                checked.reached.contains(wanted),
                "the draws no longer reach {wanted}: {:?}",
                checked.reached
            );
        }
    }
    if family == "web.restingMaxLoss" {
        for wanted in ["entry", "resizeUp", "resizeDown", "moveEntry"] {
            assert!(
                checked.reached.contains(wanted),
                "the draws no longer move a stop on {wanted}: {:?}",
                checked.reached
            );
        }
    }
    if family == "web.coinbase" {
        // a shard draws fewer cases, and still reaches each
        for wanted in [
            "move",
            "shrink",
            "clear",
            "take back",
            "auto-part-uncovered",
            "auto-stop-too-large",
            "auto-leftover-stop",
            "auto-leftover-stops",
            "auto-cancel-failed",
        ] {
            assert!(
                checked.reached.contains(wanted),
                "the draws no longer reach {wanted}: {:?}",
                checked.reached
            );
        }
        // one stop or several: a shard may draw only one of the two
        assert!(
            checked.reached.contains("auto-leftover-stop-manual")
                || checked.reached.contains("auto-leftover-stops-manual"),
            "the draws no longer reach a leftover stop the trader must cancel: {:?}",
            checked.reached
        );
        assert!(!checked.reached.contains("amend"), "Coinbase takes none");
    }
    if family == "web.repeatedAdds"
        && ["ENFORCED_RISK_PARITY_SCALE", "ENFORCED_RISK_WEB_RUNS"]
            .iter()
            .all(|name| std::env::var_os(name).is_none())
    {
        // case i runs in shard i mod n, so the shards' counts add up to the 40 cases of the whole family
        let (k, n) = part.unwrap_or((0, 1));
        let count = (0..40).filter(|case| case % n == k).count();
        assert_eq!(checked.cases[family], count, "{label}: the case count");
    }
    if family == "web.plannedStops" {
        if std::env::var_os("ENFORCED_RISK_PARITY_SCALE").is_none() {
            assert_eq!(checked.cases[family], 400, "the oracle's case count");
        }
        for wanted in PLANNED_REACHED {
            assert!(
                checked.reached.contains(wanted),
                "the draws no longer reach {wanted}: {:?}",
                checked.reached
            );
        }
    }
    assert_agrees(&label, &checked);
}

macro_rules! web_family {
    ($($name:ident => $family:literal $(, shard $k:literal of $n:literal)?;)*) => {$(
        #[test]
        #[ignore = "needs ENFORCED_RISK_NX_ROOT (an NX checkout); CI runs it in nx-integration.yml"]
        fn $name() {
            check_family($family, web_family!(@shard $($k, $n)?));
        }
    )*
        /// Every family a test above checks, with the shard it runs.
        const TESTED: &[(&str, Option<(usize, usize)>)] =
            &[$(($family, web_family!(@shard $($k, $n)?))),*];
    };
    (@shard) => { None };
    (@shard $k:literal, $n:literal) => { Some(($k, $n)) };
}

// The maintainer families run as shards so each test stays under CI's 120 s per-test cap (TEAL-544).
web_family! {
    web_owned_record => "web.ownedRecord";
    web_ownership => "web.ownership";
    web_auto_stop_options_of => "web.autoStopOptionsOf";
    web_core_book_of => "web.coreBookOf";
    web_decide_opening => "web.decideOpening";
    web_attached_stop => "web.attachedStop";
    web_auto_stop_worded => "web.autoStopWorded";
    web_attached_stop_venues => "web.attachedStopVenues";
    web_past_max_loss_alone => "web.pastMaxLossAlone";
    web_placement_amount_of => "web.placementAmountOf";
    web_stop_lots => "web.stopLots";
    web_maintainer_0 => "web.maintainer", shard 0 of 4;
    web_maintainer_1 => "web.maintainer", shard 1 of 4;
    web_maintainer_2 => "web.maintainer", shard 2 of 4;
    web_maintainer_3 => "web.maintainer", shard 3 of 4;
    web_closed_trade_0 => "web.closedTrade", shard 0 of 2;
    web_closed_trade_1 => "web.closedTrade", shard 1 of 2;
    web_saved_max_loss_0 => "web.savedMaxLoss", shard 0 of 2;
    web_saved_max_loss_1 => "web.savedMaxLoss", shard 1 of 2;
    web_resting_entry_stop => "web.restingEntryStop";
    web_resting_max_loss_0 => "web.restingMaxLoss", shard 0 of 2;
    web_resting_max_loss_1 => "web.restingMaxLoss", shard 1 of 2;
    web_coinbase_0 => "web.coinbase", shard 0 of 4;
    web_coinbase_1 => "web.coinbase", shard 1 of 4;
    web_coinbase_2 => "web.coinbase", shard 2 of 4;
    web_coinbase_3 => "web.coinbase", shard 3 of 4;
    web_maintainer_books_0 => "web.maintainerBooks", shard 0 of 2;
    web_maintainer_books_1 => "web.maintainerBooks", shard 1 of 2;
    web_blofin_slot_0 => "web.blofinSlot", shard 0 of 2;
    web_blofin_slot_1 => "web.blofinSlot", shard 1 of 2;
    web_coinbase_entry_stop => "web.coinbaseEntryStop";
    web_late_replacement_0 => "web.lateReplacement", shard 0 of 4;
    web_late_replacement_1 => "web.lateReplacement", shard 1 of 4;
    web_late_replacement_2 => "web.lateReplacement", shard 2 of 4;
    web_late_replacement_3 => "web.lateReplacement", shard 3 of 4;
    web_gathered_stops_0 => "web.gatheredStops", shard 0 of 4;
    web_gathered_stops_1 => "web.gatheredStops", shard 1 of 4;
    web_gathered_stops_2 => "web.gatheredStops", shard 2 of 4;
    web_gathered_stops_3 => "web.gatheredStops", shard 3 of 4;
    web_repeated_adds_0 => "web.repeatedAdds", shard 0 of 2;
    web_repeated_adds_1 => "web.repeatedAdds", shard 1 of 2;
    web_planned_stops => "web.plannedStops";
}

#[test]
fn every_family_has_a_test() {
    let mut tested: Vec<&str> = TESTED.iter().map(|(family, _)| *family).collect();
    tested.dedup();
    assert_eq!(tested, FAMILIES, "web_family! must list FAMILIES, in order");
}

/// The shards of a family together run each of its cases once: every remainder of the same count, none twice.
#[test]
fn every_shard_of_a_family_has_a_test() {
    for family in FAMILIES {
        let shards: Vec<_> = TESTED
            .iter()
            .filter(|(tested, _)| *tested == family)
            .map(|(_, shard)| *shard)
            .collect();
        let whole: Vec<_> = match shards.len() {
            1 => vec![None],
            n => (0..n).map(|k| Some((k, n))).collect(),
        };
        assert_eq!(
            shards, whole,
            "{family}: the tests must run every shard once"
        );
    }
}

/// The oracle and this suite run the same families: one case each, both directions.
#[test]
#[ignore = "needs ENFORCED_RISK_NX_ROOT (an NX checkout); CI runs it in nx-integration.yml"]
fn web_families_match() {
    let checked = check_oracle("families", &[("ENFORCED_RISK_PARITY_SCALE", "0")]);
    let printed: Vec<&str> = checked.cases.keys().map(String::as_str).collect();
    let mut expected = FAMILIES.to_vec();
    expected.sort_unstable();
    assert_eq!(
        printed, expected,
        "the oracle's families differ from FAMILIES (and the web_family! tests)"
    );
    assert_agrees("families", &checked);
}

/// The public log lists every divergent case and never a value: no size, no price, no error text.
#[test]
fn the_summary_lists_every_case_without_its_values() {
    let found = [
        "output.sends[2].at: expected Num(10600.0), Rust Num(10950.0)",
        "output.sends: length 13 != 8",
        "output.warnings: length 3 != 4",
        "output.held[5].currency: expected Str(\"SECRETUSD\"), missing in Rust",
        "output.extra: unexpected in Rust: Num(0.777)",
        "the web oracle threw: \"Error: at /private/web.ts: 0.777\"",
        "panicked: price 0.777: SECRETUSD",
    ];
    let list = found
        .iter()
        .enumerate()
        .map(|(id, found)| {
            let detail = format!("web.maintainer#{id}: {found}\n  rust: 0.777\n  input: 0.777");
            (id as f64, detail)
        })
        .collect();
    let checked = Checked {
        cases: BTreeMap::from([("web.maintainer".to_string(), 150)]),
        failures: BTreeMap::from([("web.maintainer".to_string(), list)]),
        unknown: Vec::new(),
        reached: BTreeSet::new(),
    };
    assert_eq!(
        summary_of(&checked).lines().collect::<Vec<_>>(),
        [
            "web.maintainer: 7 of 150 cases differ",
            "  web.maintainer#0 output.sends[2].at: different value",
            "  web.maintainer#1 output.sends: Rust has fewer",
            "  web.maintainer#2 output.warnings: Rust has more",
            "  web.maintainer#3 output.held[5].currency: missing in Rust",
            "  web.maintainer#4 output.extra: only in Rust",
            "  web.maintainer#5 web threw",
            "  web.maintainer#6 Rust threw",
        ]
    );
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_else(|| "non-text panic".to_string())
}
