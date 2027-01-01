//! One account's grids: what the strategy asks of the server that hosts it, and what the
//! server says about them. The strategy itself is `safe-cex-algo-grid`.
use super::{Notice, Port, bounded_read};
use crate::ended_grids::Keeper;
use safe_cex_algo_grid::factory::{GridFactory, GridHost, GridJob};
use safe_cex_algo_grid::{Fees, GridSide, Margin, MarketRules, PlanContext, StopReason, Terms};
use safe_cex_algos::{AccountPort, AlgoCx, AlgoFactory, AlgoStore};
use safe_cex_chaser::ChaserBook;
use safe_cex_engine::engine::Command;
use safe_cex_engine::model::{MarginType, Market};
use safe_cex_engine::store::MarketSetting;
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(crate) const GRIDS_NEED_DELEGATED: &str =
    "Grids need Delegated mode, so they can trade while your browser is closed";
/// Hyperliquid's limit on one account's open orders before volume raises it.
const OPEN_ORDERS: usize = 1_000;
/// Hyperliquid refuses a price with more significant digits, whole numbers apart.
const PRICE_DIGITS: u32 = 5;
/// A plan asked for again within this reuses the leverage it read.
const LEVERAGE_FRESH: Duration = Duration::from_secs(10);
/// How often a running grid's leverage is copied from the account, or read if it never was.
const LEVERAGE_EVERY: Duration = Duration::from_secs(60);

pub(super) struct Grids {
    pub factory: GridFactory,
    host: Rc<Host>,
    cx: AlgoCx,
    /// This drain has paused them already.
    drained: Cell<bool>,
    /// The rows clients were last sent.
    published: RefCell<Vec<Value>>,
    /// The router's list of ended grids, if this box is set up for it.
    ended: Option<Keeper>,
}

struct Host {
    port: Rc<Port>,
    book: Rc<ChaserBook>,
    twap: Rc<safe_cex_algo_twap::factory::TwapFactory>,
    /// The leverage and margin mode of markets a grid was planned on.
    settings: RefCell<HashMap<String, MarketSetting>>,
    /// When the venue last reported them. The account's own row is a guess until then.
    read: RefCell<HashMap<String, Instant>>,
}

impl Grids {
    /// `cx` is the account's own, with the grids' orders tapped.
    pub(super) fn new(
        port: Rc<Port>,
        cx: AlgoCx,
        book: Rc<ChaserBook>,
        twap: Rc<safe_cex_algo_twap::factory::TwapFactory>,
        ended: Option<std::sync::Arc<crate::ended_grids::Link>>,
    ) -> Rc<Self> {
        let host = Rc::new(Host {
            port,
            book,
            twap,
            settings: RefCell::default(),
            read: RefCell::default(),
        });
        let factory = GridFactory::new(cx.clone(), host.clone());
        let grids = Rc::new(Self {
            ended: ended.map(|link| Keeper::new(link, factory.clone())),
            factory,
            host,
            cx: cx.clone(),
            drained: Cell::new(false),
            published: RefCell::default(),
        });
        if grids.ended.is_some() {
            let keeping = grids.clone();
            cx.spawn(async move {
                let port = &keeping.host.port;
                let signs = || port.running.server_signs(port.page_signs);
                if let Some(ended) = &keeping.ended {
                    ended.run(signs).await;
                }
            });
        }
        let keeping = grids.clone();
        cx.spawn(async move {
            loop {
                tokio::time::sleep(LEVERAGE_EVERY).await;
                keeping.keep_leverage().await;
            }
        });
        grids
    }

    /// Why this account can't take a grid op at all. A stop is always let through.
    pub(super) fn refusal(&self, op: &str) -> Option<&'static str> {
        let port = &self.host.port;
        op_refusal(
            op,
            port.running.server_signs(port.page_signs),
            self.host.starts(),
        )
    }

    /// Reads the market's leverage from the venue, then answers with a `grid:plan` event.
    pub(super) fn plan(self: &Rc<Self>, data: &str) -> Result<(), String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Ask {
            request_id: String,
            symbol: String,
        }
        let ask: Ask = serde_json::from_str(data).map_err(|error| format!("grid:plan: {error}"))?;
        let (grids, data) = (self.clone(), data.to_owned());
        self.cx.spawn(async move {
            let planned = match grids.host.read_leverage(&ask.symbol).await {
                Ok(()) => grids.factory.handle("grid:plan", &data, &grids.cx),
                Err(error) => Err(error),
            };
            if let Err(error) = planned {
                let answer = json!({"requestId": ask.request_id, "error": error});
                grids.cx.port.emit("grid:plan", answer.to_string());
            }
        });
        Ok(())
    }

    /// Before an op acts: the account's present leverage on its market and every grid's.
    pub(super) async fn refresh(&self, data: &str) {
        let named = serde_json::from_str::<Value>(data)
            .ok()
            .and_then(|data| Some(data["symbol"].as_str()?.to_owned()));
        let symbols = self.symbols().into_iter().chain(named).collect();
        self.host.copy_leverage(symbols).await;
        // Last, so that nothing waits between this and the op.
        if let Some(ended) = &self.ended {
            ended.check();
        }
    }

    fn symbols(&self) -> Vec<String> {
        let jobs = self.factory.jobs().into_iter();
        jobs.map(|job| job.symbol).collect()
    }

    /// A restored grid was planned on another server, so this one never read its leverage.
    async fn keep_leverage(&self) {
        self.read_missing().await;
        self.host.copy_leverage(self.symbols()).await;
        self.factory.check_restored();
    }

    /// Holds the grids a client brought back to the account as it is now. That needs their
    /// leverage, so it doesn't wait for the next round of `keep_leverage`.
    pub(super) fn check_restored(self: &Rc<Self>) {
        let grids = self.clone();
        self.cx.spawn(async move { grids.keep_leverage().await });
    }

    async fn read_missing(&self) {
        let symbols = self.symbols();
        for symbol in &symbols {
            if !self.host.read.borrow().contains_key(symbol) && self.host.port.running.io_allowed()
            {
                // Tried again next time. Re-anchoring and a restored grid's resume wait for it.
                let _ = self.host.read_leverage(symbol).await;
            }
        }
    }

    /// Sends clients the grids' rows if they changed.
    pub(super) fn publish(&self) {
        let rows = self.factory.active_grids();
        if *self.published.borrow() != rows {
            self.published.replace(rows.clone());
            self.host.port.handle.store_grids(rows);
        }
    }

    /// Pauses every grid once as a drain begins, or as the server stops signing: a grid never
    /// ends by itself, so waiting for one would block every release.
    pub(super) fn follow_drain(&self, draining: Option<StopReason>) {
        let Some(reason) = draining else {
            self.drained.set(false);
            return;
        };
        if !self.drained.replace(true) {
            self.factory.pause_all(reason);
        }
    }

    /// Ends every grid for a nuke, and names to it what may still trade.
    pub(super) async fn stop_for_nuke(
        &self,
        cleanup: &safe_cex_algos::cleanup::NukeCleanup,
    ) -> Vec<String> {
        let stop = self.factory.stop_for_nuke().await;
        for (symbol, id) in &stop.left {
            cleanup.note_left_open(symbol, id.as_deref());
        }
        stop.stopped
    }
}

impl Host {
    /// The operator's switch (contract, section 10).
    fn starts(&self) -> bool {
        self.port.running.grid_starts.load(Ordering::Relaxed)
    }

    async fn read_leverage(&self, symbol: &str) -> Result<(), String> {
        let read = self.read.borrow().get(symbol).copied();
        if read.is_none_or(|at| at.elapsed() >= LEVERAGE_FRESH) {
            let id = self.port.next_command_id();
            let command = Command::FetchLeverage {
                command: id,
                symbol: symbol.to_owned(),
            };
            bounded_read(&self.port, id, command, None)
                .await
                .map_err(|error| format!("Couldn’t read {symbol}’s leverage: {}", error.message))?;
            self.read
                .borrow_mut()
                .insert(symbol.to_owned(), Instant::now());
        }
        self.copy_leverage(vec![symbol.to_owned()]).await;
        Ok(())
    }

    /// The engine keeps a read market's row current as the account changes it.
    async fn copy_leverage(&self, symbols: Vec<String>) {
        let read = self.port.handle.read(move |store| {
            let rows = symbols.into_iter();
            rows.filter_map(|symbol| Some((store.setting(&symbol)?, symbol)))
                .collect::<Vec<_>>()
        });
        for (setting, symbol) in read.await.into_iter().flatten() {
            self.settings.borrow_mut().insert(symbol, setting);
        }
    }
}

impl GridHost for Host {
    fn context(&self, symbol: &str) -> Result<PlanContext, String> {
        let Terms { market, fees } = self.terms(symbol)?;
        let setting = match self.read.borrow().contains_key(symbol) {
            true => self.settings.borrow().get(symbol).copied(),
            false => None,
        };
        let setting =
            setting.ok_or("The market’s leverage isn’t known yet. Review the plan again, or try again in a moment.")?;
        let store = self.port.store();
        let margin = match setting.margin_type {
            Some(MarginType::Isolated) => Margin::Isolated {
                leverage: setting.leverage,
            },
            Some(MarginType::Cross) => Margin::Cross {
                equity: cross_equity(&store, symbol)?,
            },
            None => return Err("The market’s margin mode isn’t known yet".into()),
        };
        let open = store
            .orders
            .iter()
            .filter(|order| !super::order_ended(order))
            .count();
        Ok(PlanContext {
            market,
            fees,
            margin,
            maintenance_rate: maintenance_rate(&store.markets[symbol])
                .ok_or("The market’s highest leverage isn’t known")?,
            open_orders_left: Some(OPEN_ORDERS.saturating_sub(open) as u32),
        })
    }

    fn terms(&self, symbol: &str) -> Result<Terms, String> {
        let store = self.port.store();
        let market = store
            .markets
            .get(symbol)
            .ok_or_else(|| format!("{symbol} isn’t available"))?;
        // A builder-deployed (HIP-3) market has its own margin pool and rules.
        if market.is_spot == Some(true) || market.id.contains(':') {
            return Err(format!("Grids aren’t available on {symbol}"));
        }
        let (Some(maker), Some(taker)) = (market.maker_fee, market.taker_fee) else {
            return Err("Your fees are still loading. Try again in a moment.".into());
        };
        let minimum = store
            .order_minimums
            .get(symbol)
            .ok_or("The market’s smallest order isn’t known yet. Try again in a moment.")?
            .limit;
        let added = self.port.handle.added_fee_rate();
        Ok(Terms {
            market: MarketRules {
                price_tick: market.precision.price,
                price_digits: Some(PRICE_DIGITS),
                amount_step: market.precision.amount,
                min_amount: minimum.amount,
                min_notional: minimum.value,
                contract_size: market.contract_size.unwrap_or(1.0),
            },
            fees: Fees {
                maker: maker + added,
                taker: taker + added,
            },
        })
    }

    fn refuses_start(&self, symbol: &str) -> Option<String> {
        // One that only reduces can't add to what the grid holds.
        let chase = self
            .book
            .active_chasers()
            .into_iter()
            .any(|chase| chase.symbol == symbol && !chase.reduce_only);
        let twap = self
            .twap
            .active_twaps(&self.port.name)
            .iter()
            .any(|twap| twap["activeMarket"]["symbol"] == symbol && twap["reduceOnly"] != true);
        start_refusal(self.starts(), chase, twap, symbol)
    }
}

/// A restored grid can place stops, so the operator's switch covers a restore as it does a start
/// (lead, 2026-12-30). A start and a resume ask [`start_refusal`].
fn op_refusal(op: &str, server_signs: bool, starts: bool) -> Option<&'static str> {
    match op {
        "grid:stop" => None,
        _ if !server_signs => Some(GRIDS_NEED_DELEGATED),
        "grid:state" if !starts => Some(
            "Restoring grids is switched off for now. Check your open orders and positions: a part-filled order may have no stop",
        ),
        _ => None,
    }
}

fn start_refusal(starts: bool, chase: bool, twap: bool, symbol: &str) -> Option<String> {
    if !starts {
        return Some("Starting grids is switched off for now. Try again later.".into());
    }
    let other = match (chase, twap) {
        (_, true) => "TWAP",
        (true, _) => "chase",
        _ => return None,
    };
    Some(format!("Stop the {other} on {symbol} first"))
}

/// Half the initial margin at the market's highest leverage, as Hyperliquid sets it. Large
/// positions fall into tiers with lower leverage, which the store does not carry.
fn maintenance_rate(market: &Market) -> Option<f64> {
    let most = market.limits.leverage.max;
    (most.is_finite() && most >= 1.0).then(|| 0.5 / most)
}

/// What a cross position on `symbol` can lose: the account's equity without open profit,
/// less what the other positions tie up.
fn cross_equity(store: &AlgoStore, symbol: &str) -> Result<f64, String> {
    let balance = store
        .balance
        .as_ref()
        .ok_or("Your balance is still loading. Try again in a moment.")?;
    let others = store
        .positions
        .iter()
        .filter(|position| position.symbol != symbol && position.contracts != 0.0);
    let tied: f64 = others
        .map(|position| {
            let notional = position.notional.abs();
            if position.margin_type == Some(MarginType::Isolated) {
                return position
                    .margin_size
                    .unwrap_or(notional / position.leverage.max(1.0));
            }
            let market = store.markets.get(&position.symbol);
            notional * market.and_then(maintenance_rate).unwrap_or(0.5)
        })
        .sum();
    Ok((balance.total + balance.upnl.min(0.0) - tied).max(0.0))
}

/// Audits each time the server itself or the strategy's own rules pause or end a grid. What
/// the user asks for has its own line.
#[derive(Default)]
pub(super) struct GridLog(RefCell<HashMap<String, bool>>);

impl GridLog {
    pub(super) fn observe(&self, who: &crate::audit::Who, op: &str, data: &str) {
        let Ok(data) = serde_json::from_str::<Value>(data) else {
            return;
        };
        match op {
            "grid:stateUpdate" => {
                for row in data["grids"].as_array().into_iter().flatten() {
                    let Some(id) = row["id"].as_str() else {
                        continue;
                    };
                    let paused = row["status"] == "paused";
                    let was = self.0.borrow_mut().insert(id.to_owned(), paused);
                    if paused && was == Some(false) {
                        log(who, "grid:paused", row);
                    }
                }
            }
            "grid:complete" => {
                if let Some(id) = data["id"].as_str() {
                    self.0.borrow_mut().remove(id);
                }
                log(who, "grid:stopped", &data);
            }
            _ => {}
        }
    }
}

fn log(who: &crate::audit::Who, op: &str, row: &Value) {
    let fields = crate::audit::algo_op(op, &row.to_string());
    let result = json!({"reason": row["reason"], "message": row["detail"]});
    crate::audit::log(who, super::ALGO_ORIGIN, &fields, result);
}

/// One notice per grid this stop pauses, and with `may_rest` that its orders may still be open.
pub(super) fn notices(jobs: &[GridJob], reason: &str, may_rest: bool) -> Vec<Notice> {
    let check = if may_rest {
        " Its orders may still be open. Check your open orders."
    } else {
        ""
    };
    let running = jobs.iter().filter(|job| !job.paused);
    running
        .map(|job| Notice {
            text: format!(
                "Grid on {} paused: {reason}. Its position and stops stay.{check}",
                job.symbol
            ),
            algo: Some(super::AlgoRef {
                kind: "grid",
                id: job.id.clone(),
            }),
            code: None,
        })
        .collect()
}

pub(super) fn opening_side(side: GridSide) -> safe_cex_engine::model::OrderSide {
    match side {
        GridSide::Long => safe_cex_engine::model::OrderSide::Buy,
        GridSide::Short => safe_cex_engine::model::OrderSide::Sell,
    }
}

#[cfg(test)]
#[path = "algo_grids_tests.rs"]
mod tests;
