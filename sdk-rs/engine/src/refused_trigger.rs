//! One mark for a resting stop or take profit the venue refused as it triggered (TEAL-1318).
//!
//! Such an end looks like a cancel, and the position stays open without its stop. A venue that can
//! tell the two apart calls [`Cx::trigger_refused`] instead of [`Cx::exchange_cancelled_row`]; an
//! open page shows the same notice as before, and a server that holds the account reads the mark
//! with [`RefusedTrigger::read`] to alert a trader whose app is closed.
use crate::Cx;
use crate::engine::CoreCx;
use crate::error::VenueError;
use crate::exchange_cancel::CancelReason;
use crate::log::{Level, LogEvent, Value, code};
use crate::model::{Order, OrderSide, OrderType};

const FIRED: &str = "fired";
const REFUSAL: &str = "refusal";

/// Why, as far as the venue's answer proves it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TriggerRefusal {
    /// Under the venue's minimum order, with its published minimum value in USD if it has one.
    BelowMinimum(Option<f64>),
    InsufficientMargin,
    Other,
}

impl TriggerRefusal {
    fn as_str(self) -> &'static str {
        match self {
            Self::BelowMinimum(_) => "belowMinimum",
            Self::InsufficientMargin => "insufficientMargin",
            Self::Other => "other",
        }
    }
}

/// Which order triggered, as far as the venue says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Triggered {
    StopLoss,
    TakeProfit,
    /// A stop or a target, and the venue does not say which.
    Pair,
}

/// The mark's fields, for a venue whose notice has words of its own. That notice also carries
/// `symbol`, `side`, `orderId`, `orderType` (without it the order reads as [`Triggered::Pair`]) and,
/// where known, `clientOrderId`. `closes` is false for a trigger that opens a position: nothing was
/// waiting for it.
pub fn mark(refusal: TriggerRefusal, closes: bool) -> Vec<(&'static str, Value)> {
    let mut fields = vec![
        (FIRED, true.into()),
        (REFUSAL, Value::StaticStr(refusal.as_str())),
        ("reduceOnly", closes.into()),
    ];
    if let TriggerRefusal::BelowMinimum(Some(minimum)) = refusal {
        fields.push(("minimumValue", minimum.into()));
    }
    fields
}

/// The notice's English for a venue that gives no words of its own. `fired` and `closes` as for
/// [`Cx::trigger_refused`].
pub fn message(exchange: &str, legs: &[Order], fired: Option<OrderType>, closes: bool) -> String {
    let kind = match legs {
        [order] => Some(order.kind),
        _ => fired,
    };
    let what = match kind {
        _ if !closes => "trigger order",
        Some(OrderType::StopLoss | OrderType::TrailingStopLoss) => "stop loss",
        Some(OrderType::TakeProfit) => "take profit",
        _ => "TP/SL order",
    };
    let symbol = legs.first().map_or("", |order| order.symbol.as_str());
    let advice = if closes {
        " Your position may still be open. Check your position."
    } else {
        ""
    };
    format!("{exchange} refused your {symbol} {what} when it triggered.{advice}")
}

pub(crate) fn side_word(side: OrderSide) -> Value {
    Value::StaticStr(match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    })
}

impl<P> Cx<'_, P> {
    /// Tells that the venue refused this trigger order as it fired, once per order. `legs` is the
    /// one order, or both of a stop and target pair that ended together. `fired` is the side of a
    /// pair the venue says had triggered (OKX and BloFin name it in `actualSide`), `None` where it
    /// does not say; for one order it is not read: pass it as [`OrderType::Conditional`] where
    /// nothing tells a stop from a target. `error` is what the venue said.
    pub fn trigger_refused(
        &mut self,
        legs: &[Order],
        fired: Option<OrderType>,
        closes: bool,
        refusal: TriggerRefusal,
        error: &VenueError,
    ) {
        self.core()
            .trigger_refused(legs, fired, closes, refusal, error)
    }
}

impl CoreCx<'_> {
    #[inline(never)]
    fn trigger_refused(
        &mut self,
        legs: &[Order],
        fired: Option<OrderType>,
        closes: bool,
        refusal: TriggerRefusal,
        error: &VenueError,
    ) {
        let mut fields = mark(refusal, closes);
        match legs {
            [] => self.notice_error_with(Level::Error, code::ORDER_REJECTED, error, Vec::new()),
            [order] => {
                let reason = match refusal {
                    TriggerRefusal::InsufficientMargin => CancelReason::Margin,
                    _ => CancelReason::of(error),
                };
                self.exchange_cancelled(order, reason, error, fields);
            }
            [first, ..] => {
                fields.push(("orderId", first.id.as_str().into()));
                fields.push(("symbol", first.symbol.as_str().into()));
                fields.push(("side", side_word(first.side)));
                if let Some(kind) = fired {
                    fields.push(("orderType", Value::StaticStr(kind.as_str())));
                }
                if let Some(id) = &first.client_order_id {
                    fields.push(("clientOrderId", id.as_str().into()));
                }
                self.notice_error_with(Level::Error, code::ORDER_REJECTED, error, fields);
            }
        }
    }
}

/// A marked notice, as a host reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct RefusedTrigger {
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    /// The order's side, opposite to the position it was to close.
    pub side: OrderSide,
    pub triggered: Triggered,
    pub refusal: TriggerRefusal,
}

impl RefusedTrigger {
    /// `None` for any other event, and for a trigger that was to open a position.
    pub fn read(event: &LogEvent) -> Option<Self> {
        let field = |name: &str| {
            let found = event.fields.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value)
        };
        let text = |name: &str| field(name).and_then(Value::as_str);
        let on = |name: &str| matches!(field(name), Some(Value::Bool(true)));
        if !on(FIRED) || !on("reduceOnly") {
            return None;
        }
        let minimum = match field("minimumValue") {
            Some(Value::Num(minimum)) => Some(*minimum),
            _ => None,
        };
        Some(Self {
            symbol: text("symbol")?.to_owned(),
            order_id: text("orderId")?.to_owned(),
            client_order_id: text("clientOrderId").map(str::to_owned),
            side: match text("side")? {
                "buy" => OrderSide::Buy,
                "sell" => OrderSide::Sell,
                _ => return None,
            },
            triggered: match text("orderType") {
                None => Triggered::Pair,
                Some(kind) if kind == OrderType::Conditional.as_str() => Triggered::Pair,
                Some(kind) if kind == OrderType::TakeProfit.as_str() => Triggered::TakeProfit,
                Some(_) => Triggered::StopLoss,
            },
            refusal: match text(REFUSAL)? {
                "belowMinimum" => TriggerRefusal::BelowMinimum(minimum),
                "insufficientMargin" => TriggerRefusal::InsufficientMargin,
                _ => TriggerRefusal::Other,
            },
        })
    }
}
