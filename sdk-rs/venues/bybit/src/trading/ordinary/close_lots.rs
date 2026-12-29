//! A reduce-only market order split into lots, where Bybit refuses the later ones with 110017
//! because the earlier ones took the whole position (TEAL-1350). Bybit's words decide what that
//! proves; recorded live 2026-12-29 for "truncated to zero".
use super::{Run, Stage, unknown_outcome};
use crate::sign::Query;
use crate::trading::REDUCE_ONLY_REFUSED_CODE;
use crate::trading::acknowledgement::Row;
use crate::{BybitLinear, Pending, Rest, Then};
use safe_cex_engine::log::Level;
use safe_cex_engine::model::{OrderSide, OrderType, PositionSide};
use safe_cex_engine::{Command, CommandId, Cx, TimerId, VenueError};

/// `/v5/position/list` lags the fills, as in `POSITION_FRAME_GUARD_MS`.
const FILL_WAIT_MS: f64 = crate::account::POSITION_FRAME_GUARD_MS;
/// A read not back by then proves nothing, and the trader is told what is known.
const READ_BOUND_MS: f64 = 5_000.0;

/// What a refused lot says of the side its order closes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Nothing is held there.
    Flat,
    /// Nothing is left for this lot: the accepted lots, or other resting reduce-only orders over
    /// a position that is still open, cover it. Bybit gives both the same words.
    Covered,
}

pub(super) fn refusal(code: i64, message: &str) -> Option<Refusal> {
    (code == REDUCE_ONLY_REFUSED_CODE).then(|| {
        let message = message.to_ascii_lowercase();
        if message.contains("position is zero")
            || message.contains("same side with current position")
        {
            Refusal::Flat
        } else {
            Refusal::Covered
        }
    })
}

/// The one order of the command, while every lot so far was accepted or found nothing left.
pub(super) struct Close {
    symbol: String,
    side: OrderSide,
    /// The orders its accepted lots became.
    pub placed: Vec<String>,
    /// Lots found nothing left, and nothing yet proves the side flat.
    pub unproven: bool,
    /// Refusals to report only if the close turns out not to be done.
    pub held: Vec<String>,
    read: Read,
}

enum Read {
    Owed,
    Waiting(TimerId),
    Out { sent_at: f64, bound: TimerId },
    Landed { flat: bool, settle: TimerId },
}

impl Close {
    pub fn of(command: &Command) -> Option<Self> {
        let Command::PlaceOrders { orders, .. } = command else {
            return None;
        };
        let [order] = orders.as_slice() else {
            return None;
        };
        (order.kind == OrderType::Market && order.reduce_only == Some(true)).then(|| Self {
            symbol: order.symbol.clone(),
            side: order.side,
            placed: Vec::new(),
            unproven: false,
            held: Vec::new(),
            read: Read::Owed,
        })
    }

    /// Whether these lots leave the close possibly done: at least one refused, each only for
    /// having nothing left, after an accepted one. `Flat` once any of them says so.
    pub fn judge(&self, rows: &[Row]) -> Option<Refusal> {
        let mut accepted = !self.placed.is_empty();
        let mut found = None;
        for row in rows {
            match row {
                Row::Accepted(_) => accepted = true,
                Row::Refused { code, message } => {
                    let refusal = refusal(*code, message).filter(|_| accepted)?;
                    if found != Some(Refusal::Flat) {
                        found = Some(refusal);
                    }
                }
            }
        }
        found
    }

    /// The orders to record for an answer that placed `own`. The engine takes no placement answer
    /// without an order: where every lot found nothing left, the one that closed the side is it.
    pub fn answered_by(&self, own: Vec<String>) -> Vec<String> {
        if own.is_empty() {
            self.placed.last().cloned().into_iter().collect()
        } else {
            own
        }
    }

    /// Bybit's own words, which the reported error replaces with ours.
    pub fn log(&self, cx: &mut Cx<'_, Pending>, id: CommandId, rows: &[Row]) {
        let mut texts: Vec<&str> = Vec::new();
        for row in rows {
            if let Row::Refused { message, .. } = row
                && !texts.contains(&message.as_str())
            {
                texts.push(message);
            }
        }
        let accepted = rows.iter().filter(|row| matches!(row, Row::Accepted(_)));
        cx.event(
            Level::Info,
            "order.close_lots",
            format!(
                "Bybit split close: {} of {} lots accepted, the rest refused with {REDUCE_ONLY_REFUSED_CODE}: {}",
                accepted.count(),
                rows.len(),
                texts.join(" | "),
            ),
            vec![("command", id.into())],
        );
    }

    fn waits_on(&self, timer: TimerId) -> bool {
        match self.read {
            Read::Owed => false,
            Read::Waiting(own) => own == timer,
            Read::Out { bound, .. } => bound == timer,
            Read::Landed { settle, .. } => settle == timer,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<'a> {
    ret_code: i64,
    #[serde(borrow)]
    result: List<'a>,
}
#[derive(serde::Deserialize)]
struct List<'a> {
    #[serde(borrow)]
    list: Vec<crate::wire::PositionRow<'a>>,
}

/// Whether `/v5/position/list` for this symbol shows nothing held on the side the order closes.
/// Only its own readable row says so: Bybit lists a flat side with size 0.
fn shows_flat(body: &str, symbol: &str, side: OrderSide) -> bool {
    let Ok(page) = serde_json::from_str::<Page<'_>>(body) else {
        return false;
    };
    let rows = page.result.list;
    if page.ret_code != 0 || rows.iter().any(|row| row.symbol != symbol) {
        return false;
    }
    let (closed, other, leg) = match side {
        OrderSide::Sell => ("Buy", "Sell", 1),
        OrderSide::Buy => ("Sell", "Buy", 2),
    };
    let own = match rows.as_slice() {
        [row] if row.position_idx == Some(0) => row,
        [a, b] => match (a.position_idx, b.position_idx) {
            (Some(1), Some(2)) | (Some(2), Some(1)) if a.position_idx == Some(leg) => a,
            (Some(1), Some(2)) | (Some(2), Some(1)) => b,
            _ => return false,
        },
        _ => return false,
    };
    match own.size.as_deref().map(str::parse::<f64>) {
        Some(Ok(0.0)) => true,
        // One-way, on the other side: the side this order closes is flat.
        Some(Ok(size)) if size > 0.0 && size.is_finite() => {
            own.position_idx == Some(0)
                && own.side.as_deref() == Some(other)
                && own.side.as_deref() != Some(closed)
        }
        _ => false,
    }
}

impl Run {
    /// Nothing proves this close done: from here on every refusal is reported as for any order.
    pub(super) fn drop_close(&mut self, cx: &mut Cx<'_, Pending>, id: CommandId) {
        for message in self
            .close
            .take()
            .map(|close| close.held)
            .unwrap_or_default()
        {
            cx.command_error(id, message);
        }
    }
}

impl BybitLinear {
    /// The lots are all answered, and a read of the side decides whether the close is done.
    pub(super) fn await_close_read(cx: &mut Cx<'_, Pending>, run: &mut Run) {
        if let Some(close) = &mut run.close
            && matches!(close.read, Read::Owed)
        {
            close.read = Read::Waiting(cx.set_timer(FILL_WAIT_MS));
        }
    }

    fn close_of(&mut self, id: CommandId) -> Option<&mut Close> {
        match &mut self.trading.ordinary.get_mut(&id)?.stage {
            Stage::Plan(run) => run.close.as_mut(),
            _ => None,
        }
    }

    pub(crate) fn close_position_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        body: Option<&str>,
    ) {
        let Some(close) = self.close_of(command) else {
            return;
        };
        let Read::Out { sent_at, bound } = close.read else {
            return;
        };
        let (symbol, side) = (close.symbol.clone(), close.side);
        let held = if side == OrderSide::Sell {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        // A stream frame the read cannot speak for wins, as in the account's own read.
        let newer = self
            .account
            .position_frame_at(&symbol)
            .is_some_and(|at| sent_at - at < FILL_WAIT_MS);
        let open = newer
            && cx.store.positions().iter().any(|position| {
                position.symbol == symbol && position.side == held && position.contracts > 0.0
            });
        let flat = !open && body.is_some_and(|body| shows_flat(body, &symbol, side));
        cx.clear_timer(bound);
        // A plan cannot seal inside another call's delivery.
        let settle = cx.set_timer(0.0);
        if let Some(close) = self.close_of(command) {
            close.read = Read::Landed { flat, settle };
        }
    }

    pub(crate) fn on_close_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let found = self.trading.ordinary.iter().find_map(|(id, entry)| {
            let Stage::Plan(run) = &entry.stage else {
                return None;
            };
            run.close.as_ref()?.waits_on(timer).then_some(*id)
        });
        let Some(id) = found else {
            return false;
        };
        let close = self.close_of(id).expect("found above");
        if matches!(close.read, Read::Waiting(_)) {
            let symbol = close.symbol.clone();
            close.read = Read::Out {
                sent_at: cx.now,
                bound: cx.set_timer(READ_BOUND_MS),
            };
            self.select_category(self.category_for(&symbol));
            let query = Query::new()
                .str("category", self.paths.category)
                .str("symbol", &symbol);
            self.send_read(
                cx,
                Rest::get("/v5/position/list", query).signed(),
                Then::Account(crate::account::Request::ClosePosition { command: id }),
            );
            return true;
        }
        let flat = matches!(close.read, Read::Landed { flat: true, .. });
        cx.event(
            Level::Info,
            "order.close_lots",
            if flat {
                "Bybit split close: a fresh read shows the side flat"
            } else {
                "Bybit split close: no fresh read shows the side flat"
            },
            vec![("command", id.into())],
        );
        let Some(mut entry) = self.trading.ordinary.remove(&id) else {
            return true;
        };
        if let Stage::Plan(run) = &mut entry.stage {
            if flat {
                run.close = None;
                run.error = None;
            } else {
                run.drop_close(cx, id);
            }
        }
        self.continue_ordinary(cx, id, entry);
        true
    }
}

/// The error a partly refused batch would carry, for lots whose refusal is not final yet.
pub(super) fn partial(error: VenueError, ids: &[String], rows: &[Row]) -> VenueError {
    let first = rows
        .iter()
        .position(|row| matches!(row, Row::Refused { .. }))
        .unwrap_or_default();
    unknown_outcome(if ids.is_empty() {
        error
    } else {
        error.partial(ids, rows.len(), first)
    })
}
