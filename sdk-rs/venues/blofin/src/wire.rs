//! Borrowed BloFin payloads; unknown fields never enter the store.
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
        return Err(format!(
            "BloFin HTTP {}: {}",
            response.status, response.body
        ));
    }
    let envelope: Envelope<'_> = serde_json::from_str(response.body).map_err(|e| e.to_string())?;
    if envelope.code == STALE_TIMESTAMP_CODE {
        return Err(STALE_TIMESTAMP_TEXT.into());
    }
    if envelope.code != "0" {
        return Err(format!("BloFin {}: {}", envelope.code, envelope.msg));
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
}
impl CandleWire {
    pub fn candle(&self) -> Option<safe_cex_engine::model::Candle> {
        match self {
            Self::Row(row) => super::candle(row),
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
                volume: c.volume.0,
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
    /// `None` when the property is absent; an explicit null or `[]` lists no legs.
    #[serde(borrow, default, deserialize_with = "nullable_attachments")]
    pub attach_algo_orders: Option<Vec<Attachment<'a>>>,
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
    #[serde(default, deserialize_with = "present_order_size")]
    pub size: Option<Number>,
    #[serde(default)]
    pub filled_size: Number,
    #[serde(default)]
    pub average_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub trigger_price: Number,
    #[serde(default, deserialize_with = "nullable_number")]
    pub order_price: Number,
    #[serde(default, deserialize_with = "present_trigger_price")]
    pub tp_trigger_price: Option<Number>,
    #[serde(default, deserialize_with = "present_trigger_price")]
    pub sl_trigger_price: Option<Number>,
    #[serde(default, deserialize_with = "present_nullable_number")]
    pub tp_order_price: Option<Number>,
    #[serde(default, deserialize_with = "present_nullable_number")]
    pub sl_order_price: Option<Number>,
    #[serde(default)]
    pub reduce_only: Option<Boolean>,
}

impl OrderRow<'_> {
    /// BloFin's documented `orders-algo` push names a trigger order's own algoId as its
    /// `tpslId`; that row is the trigger order, not a native TP/SL order.
    pub fn drop_trigger_tpsl_alias(&mut self) {
        if self.order_type == "trigger" && !self.algo_id.is_empty() && self.tpsl_id == self.algo_id
        {
            self.tpsl_id = Str::default();
        }
    }

    pub fn attachment(&self) -> Option<&Attachment<'_>> {
        self.attach_algo_orders.as_deref().and_then(<[_]>::first)
    }

    /// The row lists its attachments and there are none (`[]` or null).
    pub fn lists_no_attachment(&self) -> bool {
        self.attach_algo_orders.as_ref().is_some_and(Vec::is_empty)
    }
}

/// A leg field read from a row and its first attachment. A row listing attachments (a
/// trigger order) sends top-level nulls beside them, so only its non-zero own value
/// outranks the attachment; an own null still clears a leg the attachment says nothing
/// about (omitted or malformed), and without attachments an explicit null clears the leg.
pub fn attached_leg(
    own: Option<Number>,
    attachment: Option<&Attachment<'_>>,
    field: fn(&Attachment<'_>) -> Option<Number>,
) -> Option<Number> {
    match attachment {
        Some(attachment) => own
            .filter(|value| value.0 != 0.0)
            .or_else(|| field(attachment).filter(|value| !value.0.is_nan()))
            .or(own),
        None => own,
    }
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
    pub margin_mode: Str<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRow {
    pub total_equity: Number,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Attachment<'a> {
    // `None` is an omitted key, null or blank reads zero (a clear), and a malformed value
    // reads NaN, which `attached_leg` treats as saying nothing.
    #[serde(default, deserialize_with = "attached_trigger_price")]
    pub tp_trigger_price: Option<Number>,
    #[serde(default, deserialize_with = "attached_trigger_price")]
    pub sl_trigger_price: Option<Number>,
    #[serde(default, deserialize_with = "attached_order_price")]
    pub tp_order_price: Option<Number>,
    #[serde(default, deserialize_with = "attached_order_price")]
    pub sl_order_price: Option<Number>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub tp_trigger_price_type: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    pub sl_trigger_price_type: Str<'a>,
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

// A missing or malformed trigger is omitted. An explicit null removes the leg.
pub fn present_trigger_price<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Number>, D::Error> {
    d.deserialize_any(SparseNumber::<false>)
}

struct SparseNumber<const SIGNED: bool>;
impl<'de, const SIGNED: bool> serde::de::Visitor<'de> for SparseNumber<SIGNED> {
    type Value = Option<Number>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a nullable trigger price")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(Some(Number(0.0)))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok((value.is_finite() && (SIGNED || value >= 0.0)).then_some(Number(value)))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        match value.trim().parse::<f64>() {
            Ok(value) => self.visit_f64(value),
            Err(_) => Ok(None),
        }
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
        Ok(None)
    }
}

fn present_order_size<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Number>, D::Error> {
    // Keep malformed input distinct from an absent property until the row family is known.
    present_nullable_number(d).map(|size| Some(size.unwrap_or(Number(f64::NAN))))
}

pub fn present_nullable_number<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Number>, D::Error> {
    d.deserialize_any(SparseNumber::<true>)
}

fn attached_trigger_price<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Number>, D::Error> {
    d.deserialize_any(AttachedPrice::<false>).map(Some)
}

fn attached_order_price<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Number>, D::Error> {
    d.deserialize_any(AttachedPrice::<true>).map(Some)
}

/// An attachment price as `SparseNumber` reads it, except that blank is a clear like
/// null and anything else unreadable is NaN.
struct AttachedPrice<const SIGNED: bool>;
impl<'de, const SIGNED: bool> serde::de::Visitor<'de> for AttachedPrice<SIGNED> {
    type Value = Number;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a nullable attached price")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(Number(0.0))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(SparseNumber::<SIGNED>
            .visit_f64::<E>(value)?
            .unwrap_or(Number(f64::NAN)))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if value.trim().is_empty() {
            return Ok(Number(0.0));
        }
        Ok(SparseNumber::<SIGNED>
            .visit_str::<E>(value)?
            .unwrap_or(Number(f64::NAN)))
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Number(f64::NAN))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Ok(SparseNumber::<SIGNED>
            .visit_seq(seq)?
            .unwrap_or(Number(f64::NAN)))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        Ok(SparseNumber::<SIGNED>
            .visit_map(map)?
            .unwrap_or(Number(f64::NAN)))
    }
}

fn nullable_attachments<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<Attachment<'de>>>, D::Error> {
    Ok(Some(
        Option::<Vec<Attachment<'de>>>::deserialize(d)?.unwrap_or_default(),
    ))
}
