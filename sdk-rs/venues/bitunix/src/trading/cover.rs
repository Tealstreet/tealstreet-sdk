//! Bitunix lists an entry's attached stop only once the entry has ended, so while a partly filled one rests its
//! filled part has none (TEAL-1292). The engine's `cover` decides what is due; these are the reads and writes.
//! A cancel needs nothing here: Bitunix then lists the entry's own stop for what had filled.
use super::*;
use safe_cex_engine::cover::{
    self as engine_cover, Attached, End, Failed, Guard, Looked, Next, Past, Proof, Purpose, Rules,
    Stage, Stops,
};
use safe_cex_engine::log::code;

const RULES: Rules = Rules {
    venue: "Bitunix",
    least: |_| 0.,
    last_resort: 0.,
    keep: 0,
};
/// Reads of the list before a placed stop counts as never shown.
const READS: u8 = 10;
const READ_PAUSE_MS: f64 = 500.;
/// How often a price is asked for before it counts as missing.
const PRICE_READS: u8 = 3;
const MARKS_KEPT: usize = 1024;
/// The most rows Bitunix puts on one page.
const PAGE: usize = 100;

/// Bitunix takes no client ID on a TP/SL order, so which stops are ours is known by their order IDs, for as long as
/// this client runs.
#[derive(Default)]
pub(super) struct Separate {
    stops: Stops,
    marks: HashMap<String, String>,
}

/// What a keep reads besides the account lists.
#[derive(Clone)]
pub(super) enum KeepRead {
    /// How our stops that are gone ended.
    History,
    /// The price, before a stop is placed again after one that fired.
    Price { reads: u8 },
    /// The separate stop just placed.
    Placed { id: String, reads: u8 },
}

pub(super) struct Keep {
    pub(super) plan: engine_cover::Cover,
    entry: Order,
    /// Account lists read so far: positions, orders, TP/SL.
    lists: u8,
    /// Whether the last of them may leave rows out.
    is_full: bool,
    /// When the stops, or their history, were last asked for.
    asked: f64,
    judged: bool,
    /// The mark of the stop being placed.
    mark: Option<String>,
    placed: Option<String>,
}

impl Keep {
    pub(super) fn read_step(symbol: &str, read: KeepRead, delay: f64) -> Step {
        Step {
            protection: None,
            path: match read {
                KeepRead::History => TPSL_HISTORY,
                KeepRead::Price { .. } => crate::TICKERS,
                KeepRead::Placed { .. } => crate::account::TPSL,
            },
            body: String::new(),
            call: Call::Keep {
                symbol: symbol.to_owned(),
                read,
            },
            delay,
        }
    }
    /// What the trader is told when a call of this command failed.
    pub(super) fn failed(
        &mut self,
        error: VenueError,
        store: &safe_cex_engine::Store,
        separate: &mut Separate,
    ) -> VenueError {
        if let Some(id) = self.placed.take() {
            return self
                .plan
                .unconfirmed()
                .partial_ids(std::slice::from_ref(&id));
        }
        let definite = matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected));
        let proof = Proof {
            definite,
            ..Proof::default()
        };
        let stops = &mut separate.stops;
        match self.plan.failed(error.clone(), proof, Some(store), stops) {
            Failed::End(error) => error,
            // One entry: what is left to say is why it has no stop.
            Failed::Cancel(_) | Failed::GoOn => {
                match self
                    .plan
                    .next(store, stops, 0., |_| Err(error.message.clone()))
                {
                    Next::Held(told) => told,
                    _ => error,
                }
            }
        }
    }
}

impl TradingState {
    pub(crate) fn keeps(&self, command: u32) -> bool {
        self.live
            .get(&command)
            .is_some_and(|live| live.keep.is_some())
    }
    /// How many rows the account list just read for this command had.
    pub(crate) fn keep_read(&mut self, command: u32, rows: usize) {
        if let Some(keep) = (self.live.get_mut(&command)).and_then(|live| live.keep.as_mut()) {
            keep.is_full = rows >= PAGE;
        }
    }
}

impl BitunixFutures {
    /// The mark of a stop this client placed for a filled part.
    pub(crate) fn separate_mark(&self, id: &str) -> Option<String> {
        self.trading.separate.marks.get(id).cloned()
    }

    pub(super) fn start_keep(&mut self, cx: &mut Cx<'_, Pending>, command: u32, id: &str) {
        let store = &*cx.store;
        let entry = match store.order(id).or_else(|| store.lost_order(id)) {
            Some(order) => {
                (order.kind == OrderType::Limit && !order.reduce_only).then(|| order.clone())
            }
            None => (store.orders().iter())
                .find(|stop| RULES.marks(stop.client_order_id.as_deref(), id))
                .map(|stop| {
                    let symbol = stop.symbol.clone();
                    let id = id.to_owned();
                    CancelOrderRef { id, symbol }.limit_stand_in()
                }),
        };
        let Some(entry) = entry else {
            return self.finish(cx, command);
        };
        let live = self.trading.live.get_mut(&command).expect("live job");
        live.keep = Some(Box::new(Keep {
            plan: engine_cover::Cover::new(RULES, Purpose::Keep, Vec::new(), Vec::new()),
            entry,
            lists: 0,
            is_full: false,
            asked: cx.now,
            judged: false,
            mark: None,
            placed: None,
        }));
        self.read_axis_for(cx, Axis::Positions, Some(command));
    }

    /// One account list is current.
    pub(super) fn keep_listed(&mut self, cx: &mut Cx<'_, Pending>, command: u32) {
        let Some(keep) = (self.trading.live.get_mut(&command)).and_then(|live| live.keep.as_mut())
        else {
            return;
        };
        keep.lists += 1;
        match keep.lists {
            1 => self.read_axis_for(cx, Axis::Orders, Some(command)),
            2 if keep.is_full && cx.store.order(&keep.entry.id).is_none() => {
                // A full list without the entry does not say that it has ended.
                keep.plan.entries.push(keep.entry.clone());
                keep.plan.unread();
                keep.judged = true;
                self.advance(cx, command);
            }
            2 => {
                keep.asked = cx.now;
                self.read_axis_for(cx, Axis::Tpsl, Some(command));
            }
            _ => {
                self.judge_keep(cx, command);
                self.advance(cx, command);
            }
        }
    }

    /// The working stops on `entry`'s side. An attached leg of any entry still waits.
    fn guards(&self, cx: &Cx<'_, Pending>, entry: &Order) -> Vec<Guard> {
        (cx.store.orders().iter())
            .filter(|stop| {
                stop.kind == OrderType::StopLoss
                    && stop.status == OrderStatus::Open
                    && stop.symbol == entry.symbol
                    && stop.side != entry.side
                    && (self.account.native.get(&stop.id)).is_some_and(|native| !native.attached)
            })
            .map(|stop| Guard {
                id: stop.id.clone(),
                tag: stop.client_order_id.clone(),
                price: Some(stop.price),
                size: stop.amount,
                // Bitunix's whole stops carry no owner, so any of them may be auto stop loss's.
                auto: true,
                from: None,
            })
            .collect()
    }

    fn judge_keep(&mut self, cx: &mut Cx<'_, Pending>, command: u32) {
        let Some(mut keep) =
            (self.trading.live.get_mut(&command)).and_then(|live| live.keep.take())
        else {
            return;
        };
        let id = keep.entry.id.clone();
        keep.plan.list = Looked::list(keep.asked, keep.is_full);
        let rests =
            |order: &&Order| matches!(order.status, OrderStatus::Open | OrderStatus::Updating);
        if let Some(entry) = cx.store.order(&id).filter(rests).cloned() {
            let native = self.account.native.get(&id);
            if native.is_some_and(|native| native.legs_unread.is_some_and(|hints| !hints.fill)) {
                keep.plan.entries.push(entry);
                keep.plan.unread();
                keep.judged = true;
                if let Some(live) = self.trading.live.get_mut(&command) {
                    live.keep = Some(keep);
                }
                return;
            }
            let attached = native.and_then(|native| {
                Some(Attached {
                    id: format!("{id}__sl"),
                    price: native.sl.filter(|price| *price > 0.)?,
                    tag: None,
                    auto: true,
                    take_profit: native.tp.is_some(),
                })
            });
            let guards = self.guards(cx, &entry);
            let filled = (entry.filled, entry.amount);
            keep.entry = entry.clone();
            keep.plan.judge(entry, filled, attached, guards);
        } else {
            // Ended: Bitunix's own stop is sized to what had filled, also after a cancel.
            let filled = self.account.filled.get(&id).copied().unwrap_or(0.);
            keep.entry.amount = filled.max(keep.entry.filled);
            let guards = self.guards(cx, &keep.entry);
            let stops = &mut self.trading.separate.stops;
            (keep.plan).filled_whole(keep.entry.clone(), guards, stops);
        }
        let stops = &self.trading.separate.stops;
        // The history names no owner, so it only says how stops this client sent have ended.
        if stops.has_any(&id) && keep.plan.wants_history(stops, cx.now) {
            keep.asked = cx.now;
            let step = Keep::read_step(&keep.entry.symbol, KeepRead::History, 0.);
            if let Some(live) = self.trading.live.get_mut(&command) {
                live.job.steps.push_back(step);
            }
        } else {
            let price = self.measure_keep(cx, &mut keep);
            if let Some(live) = self.trading.live.get_mut(&command) {
                live.job.steps.extend(price);
            }
        }
        if let Some(live) = self.trading.live.get_mut(&command) {
            live.keep = Some(keep);
        }
    }

    /// Judges the keep, or names the price read that has to come first.
    fn measure_keep(&mut self, cx: &mut Cx<'_, Pending>, keep: &mut Keep) -> Option<Step> {
        let stops = &self.trading.separate.stops;
        if let Some(symbol) = keep.plan.wants_price(stops, cx.store, cx.now) {
            keep.asked = cx.now;
            let read = KeepRead::Price { reads: PRICE_READS };
            return Some(Keep::read_step(&symbol, read, 0.));
        }
        keep.judged = true;
        for part in std::mem::take(&mut keep.plan.judged) {
            let entry = &part.entry;
            let long = entry.side == OrderSide::Buy;
            let held = (cx.store.positions().iter())
                .filter(|held| held.symbol == entry.symbol)
                .filter(|held| (held.side == PositionSide::Long) == long)
                .map(|held| held.contracts.abs())
                .sum();
            let step = (cx.store.market(&entry.symbol)).map_or(0., |m| m.precision.amount);
            let stops = &mut self.trading.separate.stops;
            keep.plan.measure(part, held, cx.store, step, stops, cx.now);
        }
        keep.plan.end_judging();
        tell(cx, &mut keep.plan);
        None
    }

    /// The next calls of a keep whose last one is answered; none left ends the command.
    pub(super) fn keep_next(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
    ) -> Result<(), VenueError> {
        let Some(live) = self.trading.live.get_mut(&command) else {
            return Ok(());
        };
        let Some(mut keep) = live.keep.take_if(|keep| keep.judged) else {
            return Ok(());
        };
        let next = if keep.plan.stage == Stage::Placing {
            let id = live.job.ids.last().cloned().unwrap_or_default();
            if let Some(mark) = keep.mark.take() {
                let marks = &mut self.trading.separate.marks;
                if marks.len() >= MARKS_KEPT {
                    marks.clear();
                }
                marks.insert(id.clone(), mark.clone());
                // The stream can list it before the answer names it.
                cx.store
                    .update_order(&id, |row| row.client_order_id = Some(mark));
            }
            keep.placed = Some(id.clone());
            let read = KeepRead::Placed { id, reads: READS };
            Ok(vec![Keep::read_step(&keep.entry.symbol, read, 0.)])
        } else {
            let stops = &mut self.trading.separate.stops;
            let next = keep.plan.next(cx.store, stops, cx.now, |_| {
                let id = safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?;
                Ok(id.replace('-', ""))
            });
            tell(cx, &mut keep.plan);
            match next {
                Next::Place(mut stop) => {
                    keep.mark = stop.client_order_id.take();
                    self.separate_stop(cx, &keep.entry.id, *stop)
                }
                Next::Drop(ids) => (self.plan_cancel(cx, &ids)).map(|job| Vec::from(job.steps)),
                Next::Held(error) => {
                    keep.judged = false;
                    return Err(error);
                }
                Next::Done | Next::Move(..) | Next::Clear(_) => {
                    if let Some(live) = self.trading.live.get_mut(&command) {
                        live.keep = Some(keep);
                    }
                    return Ok(());
                }
            }
        };
        let live = self.trading.live.get_mut(&command).expect("live job");
        live.keep = Some(keep);
        match next {
            Ok(steps) => {
                live.job.steps.extend(steps);
                Ok(())
            }
            Err(error) => Err(error::not_sent(error, ErrorKind::InvalidInput)),
        }
    }

    /// The separate stop keeps the attached one's trigger source and execution price.
    fn separate_stop(
        &self,
        cx: &Cx<'_, Pending>,
        entry: &str,
        mut stop: PlaceOrderOpts,
    ) -> Result<Vec<Step>, String> {
        let native = self.account.native.get(entry);
        stop.sl_trigger_type = native.and_then(|native| native.sl_stop);
        let limit = (native.filter(|native| native.sl_execution == "LIMIT"))
            .map(|native| native.sl_limit)
            .filter(|price| *price > 0.);
        let steps = self.payloads(cx, &stop)?.into_iter().map(|(path, mut p)| {
            if let Some(price) = limit {
                p.sl_order_type = Some("LIMIT".into());
                p.sl_order_price = Some(num::format(price));
            }
            Step {
                protection: None,
                path,
                body: text(&p),
                call: Call::Place {
                    clients: Vec::new(),
                    batch: false,
                },
                delay: 0.,
            }
        });
        Ok(steps.collect())
    }

    pub(super) fn keep_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let command = request.command;
        let Call::Keep { symbol, read } = request.step.call else {
            return;
        };
        let data = error::response_data(&response, false).ok();
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        live.current = Some((request.slot, request.context));
        let Some(mut keep) = live.keep.take() else {
            return;
        };
        let mut again = None;
        let answered = match &read {
            KeepRead::History => match data.and_then(history_rows) {
                Some((total, rows)) => {
                    let past = self.past_stops(&rows);
                    let is_full = rows.len() >= PAGE || total > rows.len() as f64;
                    let times = rows.iter().map(|row| crate::wire::time_ms(&row.ctime));
                    let looked = Looked::past(keep.asked, is_full, times);
                    let stops = &mut self.trading.separate.stops;
                    keep.plan.history(&past, looked, stops, cx.now);
                    again = self.measure_keep(cx, &mut keep);
                    true
                }
                None => false,
            },
            KeepRead::Price { reads } => {
                let price = data.and_then(|data| ticker_price(data, &symbol));
                if price.is_none() && *reads > 1 {
                    keep.asked = cx.now + READ_PAUSE_MS;
                    let read = KeepRead::Price { reads: reads - 1 };
                    again = Some(Keep::read_step(&symbol, read, READ_PAUSE_MS));
                } else {
                    keep.plan.price(price, keep.asked);
                    self.measure_keep(cx, &mut keep);
                }
                true
            }
            KeepRead::Placed { id, reads } => {
                let rows = data.and_then(|data| {
                    serde_json::from_str::<Vec<crate::wire::OrderRow<'_>>>(data).ok()
                });
                let listed = rows.is_some_and(|rows| {
                    (rows.iter()).any(|row| row.order_id == id.as_str() && row.sl_price.is_some())
                });
                if listed {
                    keep.placed = None;
                    let stops = &mut self.trading.separate.stops;
                    keep.plan.shown(cx.store, stops);
                } else if *reads > 1 {
                    let read = KeepRead::Placed {
                        id: id.clone(),
                        reads: reads - 1,
                    };
                    again = Some(Keep::read_step(&symbol, read, READ_PAUSE_MS));
                }
                listed || again.is_some()
            }
        };
        let live = self.trading.live.get_mut(&command).expect("live job");
        live.keep = Some(keep);
        live.job.steps.extend(again);
        if answered {
            return self.advance(cx, command);
        }
        let error = error::not_sent(
            "Bitunix did not say how an earlier stop ended",
            ErrorKind::Network,
        );
        self.end(cx, command, error);
    }

    fn past_stops(&self, rows: &[crate::wire::OrderRow<'_>]) -> Vec<Past> {
        let marks = &self.trading.separate.marks;
        let past = rows.iter().filter_map(|row| {
            Some(Past {
                tag: marks.get(row.order_id.as_ref())?.clone(),
                size: row.sl_qty.unwrap_or_default().0,
                end: match &*row.order_status {
                    "CANCELED" | "SYSTEM_CANCELED" => Some(End::Cancelled),
                    // The market order it became has a row of its own, so this one names no fill.
                    "FILLED" => Some(End::Fired { closed: None }),
                    "FAILED" => Some(End::Fired { closed: Some(0.) }),
                    _ => None,
                },
            })
        });
        past.collect()
    }
}

/// The mark price, else the last price, in Bitunix's own ticker rows.
fn ticker_price(data: &str, symbol: &str) -> Option<f64> {
    let rows = serde_json::from_str::<Vec<crate::wire::Daily<'_>>>(data).ok()?;
    let row = rows.iter().find(|row| &*row.symbol == symbol)?;
    [row.mark_price.0, row.last.0]
        .into_iter()
        .find(|price| *price > 0.)
}

pub(super) fn tell(cx: &mut Cx<'_, Pending>, plan: &mut engine_cover::Cover) {
    for (level, text) in plan.take_said() {
        cx.notice(level, code::ORDER_PARTIALLY_FILLED, text);
    }
}
