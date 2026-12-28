//! A plain limit amend sized by what the order has really filled (TEAL-1185).
//! `orderStatus` keeps an open order's placement size, so the open-orders row sizes the
//! amend; once the order has ended, its own final status settles any fill in between.
use super::*;

/// How often an open order missing from the open-orders read is looked up again.
const LISTING_READS: u8 = 2;
const LISTING_RETRY_MS: f64 = 300.;
const FINAL_RETRY_MS: f64 = 200.;
/// Each cut can itself be raced by a fill; past this many the user is told instead.
const MAX_CUTS: u8 = 3;

pub(super) const FILL_UNKNOWN: &str =
    "how much of this order has filled could not be confirmed; the order was not changed";

/// What one amend knows about its order's fills.
#[derive(Default)]
pub(super) struct Fills {
    /// The open-orders row's original and open size: unread, not listed, or listed.
    listed: Option<Option<(f64, f64)>>,
    /// The open order's size in its own status, held while the listing is read.
    status: Option<(f64, f64)>,
    listing_reads: u8,
    /// The fills the last write was sized with.
    counted: f64,
    /// The modify last sent, which a cut repeats with a smaller size.
    sent: Option<PlaceOrderOpts>,
    /// The source has ended and its final fills are being read.
    closing: Option<Closing>,
    cuts: u8,
    /// Why no replacement follows. A parked plan ends only from its own callback.
    unplaced: Option<VenueError>,
}
enum Closing {
    /// Cancelled: its replacement is not placed yet.
    Cancelled,
    /// Modified: this order rests in its place.
    Replaced(Box<Order>),
}

/// The size on the lot grid that never exceeds `amount`, forgiving float noise.
pub(super) fn lot_floor(amount: f64, step: f64) -> f64 {
    let nearest = num::adjust(amount, step);
    if step > 0. && nearest > amount + step * 1e-6 {
        num::adjust(nearest - step, step)
    } else {
        nearest
    }
}

fn may_be_larger(symbol: &str) -> String {
    format!(
        "Your {symbol} order filled further while it was being changed, so the new order may still be open for more than you asked. Check your open orders."
    )
}

impl Job {
    pub(super) fn reading_final_fills(&self) -> bool {
        self.fills.as_ref().is_some_and(|f| f.closing.is_some())
    }
    /// The amend itself is done; this job is now cutting its new order down.
    pub(super) fn cutting(&self) -> bool {
        self.fills.as_ref().is_some_and(|f| f.cuts > 0)
    }
    /// What is filled of an open order of `total`, or `None` when it is not proven.
    pub(super) fn listed_fill(&self, total: f64) -> Option<f64> {
        let (orig, open) = self.fills.as_ref()?.listed??;
        (orig == total && open.is_finite() && (0. ..=orig).contains(&open)).then_some(orig - open)
    }
    pub(super) fn take_unplaced(&mut self) -> Option<VenueError> {
        match self.fills.as_mut().and_then(|fills| fills.unplaced.take()) {
            Some(error) => Some(error),
            None => self.take_gone_error(),
        }
    }
    pub(super) fn count_fills(&mut self, filled: f64) {
        if let Some(fills) = self.fills.as_mut() {
            fills.counted = filled;
        }
    }
    pub(super) fn remember_modify(&mut self, step: &Step) {
        if let (Some(fills), Step::Modify { opts, .. }) = (self.fills.as_mut(), step) {
            fills.sent = Some((**opts).clone());
        }
    }
}

impl Hyperliquid {
    pub(crate) fn amend_fills_unread(&self) -> bool {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.fills.as_ref())
            .is_some_and(|fills| fills.status.is_some() && fills.listed.is_none())
    }
    pub(crate) fn set_amend_fills(&mut self, row: Option<(f64, f64)>) {
        if let Some(fills) = self.trading.active.as_mut().and_then(|j| j.fills.as_mut()) {
            fills.listed = Some(row);
        }
    }
    /// An open plain limit is sized from the open-orders listing, read after its status and
    /// again when the listing missed it. `false` once that evidence is in.
    pub(super) fn list_amend_source(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        status: (f64, f64),
    ) -> bool {
        let Some(fills) = self.trading.active.as_mut().and_then(|j| j.fills.as_mut()) else {
            return false;
        };
        fills.status = Some(status);
        match fills.listed {
            None => self.read_amend_source(cx, id, amend),
            Some(None) if fills.listing_reads < LISTING_READS => {
                fills.listing_reads += 1;
                fills.listed = None;
                // An order leaves the listing when it ends, so its status is asked again too.
                fills.status = None;
                self.trading.amend_retry =
                    Some((cx.set_timer(LISTING_RETRY_MS), id.to_owned(), amend));
            }
            Some(_) => return false,
        }
        true
    }
    /// The listing answered: the held status goes on with it.
    pub(crate) fn amend_status_held(&self) -> Option<(f64, f64)> {
        self.trading.active.as_ref()?.fills.as_ref()?.status
    }
    /// The write that ended the source was accepted: hold the job until HL says how much of
    /// it had filled. `false` when this job sizes nothing from fills.
    pub(super) fn read_final_fills(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &safe_cex_engine::request_context::Context,
        successor: Option<Order>,
    ) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        let (Some(fills), Some(source)) = (job.fills.as_mut(), job.amend_source.clone()) else {
            return false;
        };
        fills.closing = Some(match successor {
            Some(order) => Closing::Replaced(Box::new(order)),
            None if matches!(job.steps.front(), Some(Step::Place(_))) => Closing::Cancelled,
            None => return false,
        });
        job.amend_deadline = Some(cx.now + AMEND_READ_MS);
        if let Err(error) = self.settle_trade_write(cx, context) {
            self.trading
                .active
                .as_mut()
                .unwrap()
                .fills
                .as_mut()
                .unwrap()
                .closing = None;
            self.finish_trade(cx, Err(error));
            return true;
        }
        let amend = self.trading.active.as_ref().unwrap().amend_owner().unwrap();
        self.trading.amend_wait = Some((cx.set_timer(AMEND_READ_MS), amend));
        self.read_amend_final(cx, &source, amend);
        true
    }
    /// The ended source's own status: `(status, original size, unfilled size)`.
    pub(crate) fn final_fills_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        read: Result<(&str, f64, f64), &str>,
    ) {
        if !self.amend_read_pending(cx, id, amend) {
            return;
        }
        let job = self.trading.active.as_mut().unwrap();
        let Some(fills) = job.fills.as_mut() else {
            return;
        };
        // An order still called open keeps its placement size, so only an ended one counts.
        let filled = match read {
            Ok((status, orig, open))
                if crate::account::terminal(status)
                    && orig.is_finite()
                    && (0. ..=orig).contains(&open)
                    && orig - open >= fills.counted - orig * 1e-9 =>
            {
                orig - open
            }
            _ => {
                let wait = match read {
                    Err(error) if error.contains("HTTP 429") => AMEND_RETRY_MS,
                    _ => FINAL_RETRY_MS,
                };
                self.trading.amend_retry = Some((cx.set_timer(wait), id.to_owned(), amend));
                return;
            }
        };
        let total = read.map_or(0., |(_, orig, _)| orig);
        let Some(closing) = fills.closing.take() else {
            return;
        };
        let missed = filled - fills.counted;
        fills.counted = filled;
        // The stream's fill flag speaks of the source, which these fills now settle.
        job.amend_filled = false;
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        match closing {
            Closing::Cancelled => self.place_what_is_left(cx, total, filled),
            Closing::Replaced(order) => {
                if missed > total * 1e-9 {
                    self.cut_replacement(cx, *order, missed);
                }
                self.release_trade_builder(cx);
            }
        }
    }
    fn place_what_is_left(&mut self, cx: &mut Cx<'_, Pending>, total: f64, filled: f64) {
        let job = self.trading.active.as_mut().unwrap();
        let wanted = job.amend_total.unwrap_or(total);
        let Some(Step::Place(opts)) = job.steps.front_mut() else {
            return;
        };
        let symbol = opts.symbol.clone();
        let step = cx.store.market(&symbol).map_or(0., |m| m.precision.amount);
        opts.amount = lot_floor((wanted - filled).max(0.), step);
        if opts.amount <= 0. {
            self.replacement_unplaced(
                cx,
                format!(
                    "Your {symbol} order had already filled before it could be changed, so nothing more was placed."
                ),
            );
            return;
        }
        let opts = opts.clone();
        if !self.amend_left_places(cx, &opts) {
            self.replacement_unplaced(
                cx,
                format!(
                    "Your {symbol} order filled further and was cancelled. The {} left is below Hyperliquid's minimum order, so it was not placed again.",
                    opts.amount
                ),
            );
            return;
        }
        self.release_trade_builder(cx);
    }
    /// Whether Hyperliquid's lot and value minimums admit this amount.
    fn amend_left_places(&self, cx: &Cx<'_, Pending>, opts: &PlaceOrderOpts) -> bool {
        amend_value(cx, opts, self.spot).is_ok_and(|(amount, value, min)| {
            amount > 0. && amount >= min && value >= MIN_ORDER_VALUE
        })
    }
    /// The source is cancelled and its replacement is deliberately not sent.
    fn replacement_unplaced(&mut self, cx: &mut Cx<'_, Pending>, text: String) {
        let mut error = not_sent(text).kind(ErrorKind::Rejected);
        error.presents = true;
        if let Some(job) = self.trading.active.as_mut() {
            // This text already says what became of the order.
            job.replacing_order = None;
            if let Some(fills) = job.fills.as_mut() {
                fills.unplaced = Some(error);
            }
        }
        self.release_trade_builder(cx);
    }
    /// The source filled `missed` more than its replacement was sized for: shrink the
    /// replacement by that much, or cancel it when that leaves nothing HL would rest.
    fn cut_replacement(&mut self, cx: &mut Cx<'_, Pending>, order: Order, missed: f64) {
        let step = cx
            .store
            .market(&order.symbol)
            .map_or(0., |m| m.precision.amount);
        let live = cx.store.order(&order.id).cloned().unwrap_or(order);
        let job = self.trading.active.as_mut().unwrap();
        let linked = job.linked_entry;
        let fills = job.fills.as_mut().unwrap();
        let Some(mut opts) = fills.sent.clone() else {
            return;
        };
        if fills.cuts >= MAX_CUTS {
            job.steps.clear();
            notice_larger(cx, &live.symbol);
            return;
        }
        fills.cuts += 1;
        fills.counted = 0.;
        opts.amount = lot_floor((opts.amount - missed).max(0.), step);
        job.amend_source = Some(live.id.clone());
        job.amend_deadline = Some(cx.now + AMEND_READ_MS);
        let cut = if self.amend_left_places(cx, &opts) {
            Step::Modify {
                source: Box::new(live),
                opts: Box::new(opts),
            }
        } else if linked {
            // Cancelling an entry takes its TP/SL with it, so it stays and the user is told.
            notice_larger(cx, &live.symbol);
            return;
        } else {
            cx.notice(
                Level::Warn,
                code::ORDER_PARTIALLY_FILLED,
                format!(
                    "Your {} order filled further while it was being changed, so the rest is being cancelled.",
                    live.symbol
                ),
            );
            Step::Cancel(vec![live])
        };
        self.trading.active.as_mut().unwrap().steps = VecDeque::from([cut]);
    }
    /// The final fills never came. Nothing is guessed: a cancelled order is not replaced, and
    /// a replacement already resting is left with a visible warning.
    pub(super) fn final_fills_unread(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        if let Some((timer, _, _)) = self.trading.amend_retry.take() {
            cx.clear_timer(timer);
        }
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        match job.fills.as_mut().and_then(|fills| fills.closing.take()) {
            Some(Closing::Replaced(order)) => {
                cx.notice(
                    Level::Warn,
                    code::ORDER_PARTIALLY_FILLED,
                    format!(
                        "Your {} order was changed, but Hyperliquid did not confirm how much of it had filled first. It may still be open for more than you asked. Check your open orders.",
                        order.symbol
                    ),
                );
                self.release_trade_builder(cx);
            }
            Some(Closing::Cancelled) => {
                let symbol = match job.steps.front() {
                    Some(Step::Place(opts)) => opts.symbol.clone(),
                    _ => String::new(),
                };
                self.replacement_unplaced(
                    cx,
                    format!(
                        "Your {symbol} order was cancelled, but Hyperliquid did not confirm how much of it had filled, so the rest was not placed again. Check your open orders and position."
                    ),
                );
            }
            None => {}
        }
    }
    /// A cut that failed. The amend itself stands, so an unsent cut only warns; one that
    /// reached Hyperliquid keeps its own outcome beside the warning.
    pub(super) fn cut_failed(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) -> bool {
        let Some(job) = self.trading.active.as_mut().filter(|job| job.cutting()) else {
            return false;
        };
        let symbol = job
            .fills
            .as_ref()
            .and_then(|fills| fills.sent.as_ref())
            .map(|opts| opts.symbol.clone())
            .unwrap_or_default();
        let unsent = job.custody.as_ref().is_some_and(|c| c.settled());
        if unsent && error.outcome == Some(Outcome::NotSent) {
            job.steps.clear();
            notice_larger(cx, &symbol);
            return true;
        }
        if !job.ids.is_empty() {
            job.stop_note = Some(may_be_larger(&symbol));
        }
        false
    }
}

fn notice_larger(cx: &mut Cx<'_, Pending>, symbol: &str) {
    cx.notice(
        Level::Warn,
        code::ORDER_PARTIALLY_FILLED,
        may_be_larger(symbol),
    );
}
