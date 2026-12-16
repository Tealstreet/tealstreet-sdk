//! The wire: JSON as the parity oracle and the wasm hosts write it, where a non-finite number travels
//! as `{"$f": "Infinity" | "-Infinity" | "NaN"}`. `serde_json::Value` cannot hold those, so inputs
//! decode into `Wire`, which deserializes the crate's types and is what their outputs serialize to.

use serde::de::{self, IntoDeserializer, Visitor};
use serde::ser::{self, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// A wire read: the error names what could not be read.
pub type Res<T> = Result<T, String>;

#[derive(Clone, Debug)]
pub enum Wire {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Wire>),
    Obj(BTreeMap<String, Wire>),
}

impl Wire {
    /// The decoded form of a JSON value, `{"$f": ...}` read back as its non-finite number.
    pub fn from_json(value: serde_json::Value) -> Res<Wire> {
        Ok(match value {
            serde_json::Value::Null => Wire::Null,
            serde_json::Value::Bool(b) => Wire::Bool(b),
            serde_json::Value::Number(n) => Wire::Num(
                n.as_f64()
                    .ok_or_else(|| format!("unreadable JSON number {n}"))?,
            ),
            serde_json::Value::String(s) => Wire::Str(s),
            serde_json::Value::Array(items) => {
                Wire::Arr(items.into_iter().map(Wire::from_json).collect::<Res<_>>()?)
            }
            serde_json::Value::Object(map) => {
                if map.len() == 1
                    && let Some(serde_json::Value::String(tag)) = map.get("$f")
                {
                    return Ok(Wire::Num(match tag.as_str() {
                        "Infinity" => f64::INFINITY,
                        "-Infinity" => f64::NEG_INFINITY,
                        "NaN" => f64::NAN,
                        other => return Err(format!("unknown non-finite tag {other}")),
                    }));
                }
                Wire::Obj(
                    map.into_iter()
                        .map(|(k, v)| Ok((k, Wire::from_json(v)?)))
                        .collect::<Res<_>>()?,
                )
            }
        })
    }

    /// Parses wire JSON text.
    pub fn parse(text: &str) -> Res<Wire> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"))?;
        Wire::from_json(value)
    }

    /// The wire as JSON text, a non-finite number as `{"$f": ...}` (the oracle's `encode`).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        let quoted = |out: &mut String, text: &str| {
            out.push_str(&serde_json::to_string(text).expect("a string serializes"));
        };
        match self {
            Wire::Null => out.push_str("null"),
            Wire::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Wire::Num(n) if n.is_finite() => {
                out.push_str(&serde_json::to_string(n).expect("a finite number serializes"))
            }
            Wire::Num(n) => {
                let tag = if n.is_nan() {
                    "NaN"
                } else if *n > 0.0 {
                    "Infinity"
                } else {
                    "-Infinity"
                };
                out.push_str(&format!("{{\"$f\":\"{tag}\"}}"));
            }
            Wire::Str(s) => quoted(out, s),
            Wire::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Wire::Obj(map) => {
                out.push('{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    quoted(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }

    /// The JSON form, for inputs the crate reads as plain JSON (raw stored settings). A non-finite
    /// number becomes null, as `JSON.stringify` writes it.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Wire::Null => serde_json::Value::Null,
            Wire::Bool(b) => serde_json::Value::Bool(*b),
            Wire::Num(n) => serde_json::Number::from_f64(*n)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Wire::Str(s) => serde_json::Value::String(s.clone()),
            Wire::Arr(items) => serde_json::Value::Array(items.iter().map(Wire::to_json).collect()),
            Wire::Obj(map) => serde_json::Value::Object(
                map.iter().map(|(k, v)| (k.clone(), v.to_json())).collect(),
            ),
        }
    }

    /// A member, or null when absent.
    pub fn get(&self, key: &str) -> &Wire {
        match self {
            Wire::Obj(map) => map.get(key).unwrap_or(&Wire::Null),
            _ => &Wire::Null,
        }
    }

    /// A member, or `None` when the caller left it out (JSON drops `undefined`).
    pub fn opt(&self, key: &str) -> Option<&Wire> {
        match self {
            Wire::Obj(map) => map.get(key),
            _ => None,
        }
    }

    /// A member that may be absent or null, read as `T`.
    pub fn maybe<T: de::DeserializeOwned>(&self, key: &str) -> Res<Option<T>> {
        self.opt(key)
            .filter(|value| !value.is_null())
            .map(Wire::read)
            .transpose()
            .map_err(|error| format!("{key}: {error}"))
    }

    /// `number | null`: `None` for null.
    pub fn maybe_number(&self) -> Res<Option<f64>> {
        if self.is_null() {
            Ok(None)
        } else {
            self.num().map(Some)
        }
    }

    /// `=== true`.
    pub fn is_true(&self) -> bool {
        matches!(self, Wire::Bool(true))
    }

    /// An object member's entries, or `None` when absent or null.
    pub fn members(&self, key: &str) -> Res<Option<&BTreeMap<String, Wire>>> {
        match self.opt(key) {
            Some(Wire::Obj(map)) => Ok(Some(map)),
            None | Some(Wire::Null) => Ok(None),
            Some(other) => Err(format!("expected an object at {key}, got {}", brief(other))),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Wire::Null)
    }

    pub fn num(&self) -> Res<f64> {
        match self {
            Wire::Num(n) => Ok(*n),
            other => Err(format!("expected a number, got {}", brief(other))),
        }
    }

    pub fn str(&self) -> Res<&str> {
        match self {
            Wire::Str(s) => Ok(s),
            other => Err(format!("expected a string, got {}", brief(other))),
        }
    }

    /// An array's items; null reads as empty.
    pub fn arr(&self) -> Res<&[Wire]> {
        match self {
            Wire::Arr(items) => Ok(items),
            Wire::Null => Ok(&[]),
            other => Err(format!("expected an array, got {}", brief(other))),
        }
    }

    /// Reads a typed value out of the wire.
    pub fn read<T: de::DeserializeOwned>(&self) -> Res<T> {
        T::deserialize(self).map_err(|error| {
            format!(
                "cannot read {}: {error}",
                std::any::type_name::<T>()
                    .rsplit("::")
                    .next()
                    .unwrap_or_default()
            )
        })
    }

    /// `JSON.stringify` drops undefined members; a `Wire` built from Rust drops `None`-skipped ones the same way.
    pub fn of<T: Serialize + ?Sized>(value: &T) -> Wire {
        value
            .serialize(WireSerializer)
            .expect("serializable output")
    }
}

/// An object of these members.
pub fn obj<const N: usize>(members: [(&str, Wire); N]) -> Wire {
    Wire::Obj(
        members
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

/// What an error names of a value: its kind, never its contents.
fn brief(value: &Wire) -> &'static str {
    match value {
        Wire::Null => "null",
        Wire::Bool(_) => "a boolean",
        Wire::Num(_) => "a number",
        Wire::Str(_) => "a string",
        Wire::Arr(_) => "an array",
        Wire::Obj(_) => "an object",
    }
}

#[derive(Debug)]
pub struct WireError(String);

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for WireError {}
impl de::Error for WireError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        WireError(msg.to_string())
    }
}
impl ser::Error for WireError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        WireError(msg.to_string())
    }
}

// ---- Deserializer ----

impl<'de> de::Deserializer<'de> for &'de Wire {
    type Error = WireError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        match self {
            Wire::Null => visitor.visit_unit(),
            Wire::Bool(b) => visitor.visit_bool(*b),
            Wire::Num(n) => {
                let integral =
                    n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0;
                if integral && !(*n == 0.0 && n.is_sign_negative()) {
                    visitor.visit_i64(*n as i64)
                } else {
                    visitor.visit_f64(*n)
                }
            }
            Wire::Str(s) => visitor.visit_borrowed_str(s),
            Wire::Arr(items) => visitor.visit_seq(de::value::SeqDeserializer::new(items.iter())),
            Wire::Obj(map) => visitor.visit_map(de::value::MapDeserializer::new(
                map.iter().map(|(k, v)| (k.as_str(), v)),
            )),
        }
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        match self {
            Wire::Num(n) => visitor.visit_f64(*n),
            _ => self.deserialize_any(visitor),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.deserialize_f64(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        match self {
            Wire::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, WireError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, WireError> {
        match self {
            Wire::Str(s) => visitor.visit_enum(s.as_str().into_deserializer()),
            Wire::Obj(map) if map.len() == 1 => {
                let (variant, value) = map.iter().next().expect("one entry");
                visitor.visit_enum(WireEnum { variant, value })
            }
            other => Err(de::Error::custom(format!(
                "expected an enum, got {other:?}"
            ))),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 char str string bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

impl<'de> IntoDeserializer<'de, WireError> for &'de Wire {
    type Deserializer = Self;
    fn into_deserializer(self) -> Self {
        self
    }
}

struct WireEnum<'de> {
    variant: &'de str,
    value: &'de Wire,
}

impl<'de> de::EnumAccess<'de> for WireEnum<'de> {
    type Error = WireError;
    type Variant = &'de Wire;
    fn variant_seed<S: de::DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, &'de Wire), WireError> {
        let variant = seed.deserialize(self.variant.into_deserializer())?;
        Ok((variant, self.value))
    }
}

impl<'de> de::VariantAccess<'de> for &'de Wire {
    type Error = WireError;
    fn unit_variant(self) -> Result<(), WireError> {
        Ok(())
    }
    fn newtype_variant_seed<S: de::DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<S::Value, WireError> {
        seed.deserialize(self)
    }
    fn tuple_variant<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, WireError> {
        de::Deserializer::deserialize_any(self, visitor)
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, WireError> {
        de::Deserializer::deserialize_any(self, visitor)
    }
}

// ---- Serializer ----

pub struct WireSerializer;

pub struct SeqOut {
    items: Vec<Wire>,
    variant: Option<&'static str>,
}

pub struct MapOut {
    map: BTreeMap<String, Wire>,
    key: Option<String>,
    variant: Option<&'static str>,
}

fn tagged(variant: Option<&'static str>, value: Wire) -> Wire {
    match variant {
        Some(name) => Wire::Obj(BTreeMap::from([(name.to_string(), value)])),
        None => value,
    }
}

impl ser::Serializer for WireSerializer {
    type Ok = Wire;
    type Error = WireError;
    type SerializeSeq = SeqOut;
    type SerializeTuple = SeqOut;
    type SerializeTupleStruct = SeqOut;
    type SerializeTupleVariant = SeqOut;
    type SerializeMap = MapOut;
    type SerializeStruct = MapOut;
    type SerializeStructVariant = MapOut;

    fn serialize_bool(self, v: bool) -> Result<Wire, WireError> {
        Ok(Wire::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_i16(self, v: i16) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_i32(self, v: i32) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_i64(self, v: i64) -> Result<Wire, WireError> {
        Ok(Wire::Num(v as f64))
    }
    fn serialize_u8(self, v: u8) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_u16(self, v: u16) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_u32(self, v: u32) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_u64(self, v: u64) -> Result<Wire, WireError> {
        Ok(Wire::Num(v as f64))
    }
    fn serialize_f32(self, v: f32) -> Result<Wire, WireError> {
        Ok(Wire::Num(f64::from(v)))
    }
    fn serialize_f64(self, v: f64) -> Result<Wire, WireError> {
        Ok(Wire::Num(v))
    }
    fn serialize_char(self, v: char) -> Result<Wire, WireError> {
        Ok(Wire::Str(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Wire, WireError> {
        Ok(Wire::Str(v.to_string()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Wire, WireError> {
        Ok(Wire::Arr(
            v.iter().map(|b| Wire::Num(f64::from(*b))).collect(),
        ))
    }
    fn serialize_none(self) -> Result<Wire, WireError> {
        Ok(Wire::Null)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Wire, WireError> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<Wire, WireError> {
        Ok(Wire::Null)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<Wire, WireError> {
        Ok(Wire::Null)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Wire, WireError> {
        Ok(Wire::Str(variant.to_string()))
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<Wire, WireError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Wire, WireError> {
        Ok(tagged(Some(variant), value.serialize(WireSerializer)?))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<SeqOut, WireError> {
        Ok(SeqOut {
            items: Vec::with_capacity(len.unwrap_or(0)),
            variant: None,
        })
    }
    fn serialize_tuple(self, len: usize) -> Result<SeqOut, WireError> {
        self.serialize_seq(Some(len))
    }
    fn serialize_tuple_struct(self, _: &'static str, len: usize) -> Result<SeqOut, WireError> {
        self.serialize_seq(Some(len))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<SeqOut, WireError> {
        Ok(SeqOut {
            items: Vec::with_capacity(len),
            variant: Some(variant),
        })
    }
    fn serialize_map(self, _: Option<usize>) -> Result<MapOut, WireError> {
        Ok(MapOut {
            map: BTreeMap::new(),
            key: None,
            variant: None,
        })
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<MapOut, WireError> {
        self.serialize_map(None)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<MapOut, WireError> {
        Ok(MapOut {
            map: BTreeMap::new(),
            key: None,
            variant: Some(variant),
        })
    }
}

impl ser::SerializeSeq for SeqOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WireError> {
        self.items.push(value.serialize(WireSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Wire, WireError> {
        Ok(tagged(self.variant, Wire::Arr(self.items)))
    }
}
impl ser::SerializeTuple for SeqOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WireError> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<Wire, WireError> {
        ser::SerializeSeq::end(self)
    }
}
impl ser::SerializeTupleStruct for SeqOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WireError> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<Wire, WireError> {
        ser::SerializeSeq::end(self)
    }
}
impl ser::SerializeTupleVariant for SeqOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WireError> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<Wire, WireError> {
        ser::SerializeSeq::end(self)
    }
}

impl ser::SerializeMap for MapOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), WireError> {
        self.key = Some(match key.serialize(WireSerializer)? {
            Wire::Str(s) => s,
            Wire::Num(n) => format!("{n}"),
            other => return Err(ser::Error::custom(format!("map key {other:?}"))),
        });
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WireError> {
        let key = self.key.take().expect("key before value");
        self.map.insert(key, value.serialize(WireSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Wire, WireError> {
        Ok(tagged(self.variant, Wire::Obj(self.map)))
    }
}
impl ser::SerializeStruct for MapOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        self.map
            .insert(key.to_string(), value.serialize(WireSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Wire, WireError> {
        Ok(tagged(self.variant, Wire::Obj(self.map)))
    }
}
impl ser::SerializeStructVariant for MapOut {
    type Ok = Wire;
    type Error = WireError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        ser::SerializeStruct::serialize_field(self, key, value)
    }
    fn end(self) -> Result<Wire, WireError> {
        ser::SerializeStruct::end(self)
    }
}
