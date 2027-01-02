//! Borrowed BloFin payloads; unknown fields never enter the store.
use crate::trading::{http_failure_text, venue_reason};
use crate::units;
use safe_cex_engine::model::Market;
use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
pub type Str<'a> = Cow<'a, str>;

// BloFin sends "" for values that do not apply; malformed text reads as 0.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Number(#[serde(deserialize_with = "safe_cex_engine::de::lenient_number")] pub f64);

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Instrument<'a> {
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(borrow)]
    pub inst_type: Str<'a>,
    #[serde(borrow)]
    pub contract_type: Str<'a>,
    #[serde(borrow)]
    pub base_currency: Str<'a>,
    #[serde(borrow)]
    pub quote_currency: Str<'a>,
    #[serde(borrow)]
    pub state: Str<'a>,
    pub contract_value: Number,
    pub min_size: Number,
    #[serde(default)]
    pub lot_size: Number,
    pub tick_size: Number,
    pub max_limit_size: Number,
    pub max_market_size: Number,
    pub max_leverage: Number,
}
/// The identity of an instrument row that failed to decode.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentKey<'a> {
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(borrow, default)]
    pub inst_type: Option<Str<'a>>,
    #[serde(borrow, default)]
    pub contract_type: Option<Str<'a>>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Tick<'a> {
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(default)]
    pub last: Number,
    #[serde(default)]
    pub open24h: Number,
    #[serde(default)]
    pub bid_price: Number,
    #[serde(default)]
    pub ask_price: Number,
    #[serde(default)]
    pub vol_currency24h: Number,
    #[serde(default)]
    pub vol24h: Number,
    #[serde(default)]
    pub funding_rate: Number,
    #[serde(default)]
    pub funding_time: Number,
}
impl Tick<'_> {
    /// The 24h volume in coins and in quote currency. BloFin sends no quote volume: a linear
    /// market's is its coins at the last price. On a coin-margined one both of BloFin's fields
    /// count contracts of a fixed dollar value, so the coins are the ones worked out.
    pub fn volumes(&self, market: &Market) -> (f64, f64) {
        match units::dollars_per_contract(market) {
            Some(dollars) => (
                units::coins(market, self.vol24h.0, self.last.0),
                self.vol24h.0 * dollars,
            ),
            None => (self.vol_currency24h.0, self.vol_currency24h.0 * self.last.0),
        }
    }
}
#[derive(Deserialize, Default)]
pub struct Arg<'a> {
    #[serde(borrow, default)]
    pub channel: Str<'a>,
    #[serde(borrow, default, rename = "instId")]
    pub inst_id: Str<'a>,
}
#[derive(Deserialize)]
pub struct Message<'a> {
    #[serde(borrow, default)]
    pub arg: Arg<'a>,
    #[serde(borrow, default)]
    pub action: Str<'a>,
    #[serde(borrow, default)]
    pub event: Str<'a>,
    #[serde(borrow, default)]
    pub code: Str<'a>,
    #[serde(borrow, default)]
    pub msg: Str<'a>,
}
#[derive(Deserialize)]
pub struct Data<T> {
    pub data: T,
}
#[derive(Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    Many(Vec<T>),
    One(T),
}
impl<T> OneOrMany<T> {
    pub fn first(&self) -> Option<&T> {
        match self {
            Self::Many(v) => v.first(),
            Self::One(v) => Some(v),
        }
    }
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Depth {
    pub bids: Vec<Vec<Number>>,
    pub asks: Vec<Vec<Number>>,
    #[serde(default)]
    pub seq_id: Option<Sequence>,
    #[serde(default)]
    pub prev_seq_id: Option<Sequence>,
    #[serde(default)]
    pub ts: Number,
}

#[derive(Deserialize)]
pub struct Envelope<'a> {
    #[serde(borrow)]
    pub code: Str<'a>,
    #[serde(borrow, default)]
    pub msg: Str<'a>,
}
/// BloFin's pre-processing refusal of an `ACCESS-TIMESTAMP` more than 60 s
/// behind its clock: a request held after signing, such as across device sleep.
pub const STALE_TIMESTAMP_CODE: &str = "152405";
const STALE_TIMESTAMP_TEXT: &str = "BloFin refused a request that arrived more than 60 seconds after it was signed (152405). If this keeps happening, check that your device clock is set automatically.";

/// The typed refusal for a 152405 body; nothing was processed.
pub fn stale_timestamp(body: &str) -> Option<safe_cex_engine::VenueError> {
    let envelope = serde_json::from_str::<Envelope<'_>>(body).ok()?;
    (envelope.code == STALE_TIMESTAMP_CODE).then(|| {
        let error = safe_cex_engine::VenueError::new(STALE_TIMESTAMP_TEXT)
            .kind(safe_cex_engine::ErrorKind::Rejected)
            .venue_code(STALE_TIMESTAMP_CODE);
        if envelope.msg.is_empty() {
            error
        } else {
            error.venue_message(envelope.msg.as_ref())
        }
    })
}

pub fn check(response: &safe_cex_engine::Response<'_>) -> Result<(), String> {
    if !(200..300).contains(&response.status) {
        let envelope = serde_json::from_str::<Envelope<'_>>(response.body).ok();
        let detail = envelope
            .as_ref()
            .filter(|envelope| envelope.code != "0" && !envelope.code.is_empty())
            .map(|envelope| (&*envelope.code, &*envelope.msg));
        return Err(http_failure_text(response.status, detail, response.body));
    }
    let envelope: Envelope<'_> = serde_json::from_str(response.body).map_err(|e| e.to_string())?;
    if envelope.code == STALE_TIMESTAMP_CODE {
        return Err(STALE_TIMESTAMP_TEXT.into());
    }
    if envelope.code != "0" {
        return Err(format!(
            "BloFin {}: {}",
            envelope.code,
            venue_reason(&envelope.msg, &envelope.code)
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "SequenceWire<'_>")]
pub struct Sequence(pub u64);
#[derive(Deserialize)]
#[serde(untagged)]
enum SequenceWire<'a> {
    Bare(u64),
    Text(#[serde(borrow)] Str<'a>),
}
impl TryFrom<SequenceWire<'_>> for Sequence {
    type Error = String;
    fn try_from(value: SequenceWire<'_>) -> Result<Self, Self::Error> {
        match value {
            SequenceWire::Bare(v) => Ok(Self(v)),
            SequenceWire::Text(v) => v
                .parse()
                .map(Self)
                .map_err(|_| "Invalid book sequence".into()),
        }
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
pub enum CandleWire {
    Row(Vec<Number>),
    Object(CandleObject),
}
#[derive(Deserialize)]
pub struct CandleObject {
    #[serde(alias = "timestamp", alias = "t", alias = "time")]
    pub ts: Number,
    #[serde(alias = "o")]
    pub open: Number,
    #[serde(alias = "h")]
    pub high: Number,
    #[serde(alias = "l")]
    pub low: Number,
    #[serde(alias = "c")]
    pub close: Number,
    #[serde(default, alias = "vol", alias = "v")]
    pub volume: Number,
    #[serde(default)]
    pub confirm: Number,
}
impl CandleWire {
    /// BloFin sends each finished bar once more, with `confirm` 1, before the next bar's first message.
    pub fn closed(&self) -> bool {
        match self {
            Self::Row(row) => row.get(8).is_some_and(|confirm| confirm.0 == 1.0),
            Self::Object(c) => c.confirm.0 == 1.0,
        }
    }
    pub fn candle(&self, dollars: Option<f64>) -> Option<safe_cex_engine::model::Candle> {
        match self {
            Self::Row(row) => super::candle(row, dollars),
            Self::Object(c) if c.ts.0 > 0.0 => Some(safe_cex_engine::model::Candle {
                timestamp: if c.ts.0 > 1e12 {
                    c.ts.0 / 1000.0
                } else {
                    c.ts.0
                },
                open: c.open.0,
                high: c.high.0,
                low: c.low.0,
                close: c.close.0,
                volume: c.volume.0 * dollars.unwrap_or(1.0),
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(from = "BooleanWire<'_>")]
pub struct Boolean(pub bool);
#[derive(Deserialize)]
#[serde(untagged)]
enum BooleanWire<'a> {
    Bare(bool),
    Text(#[serde(borrow)] Str<'a>),
}
impl From<BooleanWire<'_>> for Boolean {
    fn from(v: BooleanWire<'_>) -> Self {
        Self(match v {
            BooleanWire::Bare(v) => v,
            BooleanWire::Text(v) => v == "true",
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OrderRow<'a> {
    #[serde(borrow, default, deserialize_with = "nullable_attachments")]
    pub attach_algo_orders: Vec<Attachment<'a>>,
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(borrow, default)]
    pub inst_type: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub order_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub ord_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub tpsl_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub algo_id: Str<'a>,
    /// On a TP/SL row, the entry whose attached leg became it when that entry filled whole; `orderId` is
    /// absent then (live 2026-12-27).
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub source_order_id: Str<'a>,
    #[serde(borrow, default)]
    pub order_category: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub order_type: Str<'a>,
    #[serde(borrow, default)]
    pub state: Str<'a>,
    /// `user_canceled` for a user's cancel (BloFin documents no other values).
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub cancel_source: Str<'a>,
    #[serde(borrow, default)]
    pub side: Str<'a>,
    #[serde(borrow, default)]
    pub position_side: Str<'a>,
    #[serde(borrow, default)]
    pub margin_mode: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub client_order_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub trigger_price_type: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub tp_trigger_price_type: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub sl_trigger_price_type: Str<'a>,
    #[serde(default)]
    pub price: Number,
    // A full-position TP/SL (sent with size -1) reads back with a null size: amount 0.
    #[serde(default, deserialize_with = "nullable_number")]
    pub size: Number,
    #[serde(default)]
    pub filled_size: Number,
    #[serde(default)]
    pub average_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub order_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub tp_trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub sl_trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub tp_order_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub sl_order_price: Number,
    #[serde(default)]
    pub reduce_only: Boolean,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PositionRow<'a> {
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(borrow, default)]
    pub inst_type: Str<'a>,
    #[serde(borrow, default)]
    pub position_side: Str<'a>,
    #[serde(borrow, default)]
    pub margin_mode: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub liquidation_price: Str<'a>,
    #[serde(deserialize_with = "position_size")]
    pub positions: Number,
    #[serde(default)]
    pub average_price: Number,
    #[serde(default)]
    pub mark_price: Number,
    #[serde(default)]
    pub unrealized_pnl: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub leverage: Number,
    #[serde(default)]
    pub maintenance_margin: Number,
}

fn position_size<'de, D: Deserializer<'de>>(d: D) -> Result<Number, D::Error> {
    safe_cex_engine::de::number(d).map(Number)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AssetRow {
    /// Wallet balance: holds position margin, leaves out unrealized PnL.
    pub balance: Number,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeverageRow<'a> {
    #[serde(borrow)]
    pub inst_id: Str<'a>,
    #[serde(borrow)]
    pub margin_mode: Str<'a>,
    #[serde(borrow)]
    pub position_side: Str<'a>,
    pub leverage: Number,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModeRow<'a> {
    #[serde(borrow, default)]
    pub position_mode: Str<'a>,
    #[serde(borrow, default)]
    multi_position: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    pub margin_mode: Str<'a>,
}
impl ModeRow<'_> {
    pub fn multi_position(&self) -> bool {
        self.multi_position
            .is_some_and(|flag| flag.get().trim_matches('"') == "true")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRow {
    pub total_equity: Number,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Attachment<'a> {
    /// BloFin's own id for this level, which an edit of it must name.
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub attach_tpsl_id: Str<'a>,
    #[serde(default, deserialize_with = "nullable_number")]
    pub tp_trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub sl_trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub tp_order_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub sl_order_price: Number,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub tp_trigger_price_type: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub sl_trigger_price_type: Str<'a>,
}

/// The id of the one attached level holding a stop (`sl`) or a take-profit. None when no level,
/// or more than one, holds it.
pub fn attached_level<'a>(levels: &'a [Attachment<'_>], sl: bool) -> Option<&'a str> {
    let mut held = levels.iter().filter(|level| {
        let trigger = if sl {
            level.sl_trigger_price
        } else {
            level.tp_trigger_price
        };
        trigger.0 > 0.0 && !level.attach_tpsl_id.is_empty()
    });
    let level = held.next()?;
    held.next().is_none().then_some(&*level.attach_tpsl_id)
}

/// The attached level holding a stop (`sl`) or a take-profit, since BloFin may list TP and SL as
/// separate levels; the first level when none holds it.
pub fn attached_leg<'l, 'a>(levels: &'l [Attachment<'a>], sl: bool) -> Option<&'l Attachment<'a>> {
    levels
        .iter()
        .find(|level| {
            if sl {
                level.sl_trigger_price.0 > 0.0
            } else {
                level.tp_trigger_price.0 > 0.0
            }
        })
        .or(levels.first())
}

pub fn nullable_text<'de, D: Deserializer<'de>>(d: D) -> Result<Str<'de>, D::Error> {
    Ok(Option::<Str<'de>>::deserialize(d)?.unwrap_or_default())
}

pub fn optional_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Number>, D::Error> {
    Ok(safe_cex_engine::de::lenient_optional_number(d)?.map(Number))
}

// Optional prices use zero as the existing "no attached protection" sentinel, and
// size zero means the whole position. Other financial fields still reject JSON null.
pub fn nullable_number<'de, D: Deserializer<'de>>(d: D) -> Result<Number, D::Error> {
    Ok(Option::<Number>::deserialize(d)?.unwrap_or_default())
}

fn nullable_attachments<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Attachment<'de>>, D::Error> {
    Ok(Option::<Vec<Attachment<'de>>>::deserialize(d)?.unwrap_or_default())
}
