//! The parity wire: JSON as the oracle writes it, where a non-finite number travels as
//! `{"$f": "Infinity" | "-Infinity" | "NaN"}`. `serde_json::Value` cannot hold those, so cases
//! decode into `Wire`, which deserializes the crate's types and is what their outputs serialize to.

use serde::de::{self, IntoDeserializer, Visitor};
use serde::ser::{self, Serialize};
use std::collections::BTreeMap;
use std::fmt;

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
    pub fn from_json(value: serde_json::Value) -> Wire {
        match value {
            serde_json::Value::Null => Wire::Null,
            serde_json::Value::Bool(b) => Wire::Bool(b),
            serde_json::Value::Number(n) => Wire::Num(n.as_f64().expect("finite JSON number")),
            serde_json::Value::String(s) => Wire::Str(s),
            serde_json::Value::Array(items) => {
                Wire::Arr(items.into_iter().map(Wire::from_json).collect())
            }
            serde_json::Value::Object(map) => {
                if map.len() == 1
                    && let Some(serde_json::Value::String(tag)) = map.get("$f")
                {
                    return Wire::Num(match tag.as_str() {
                        "Infinity" => f64::INFINITY,
                        "-Infinity" => f64::NEG_INFINITY,
                        "NaN" => f64::NAN,
                        other => panic!("unknown non-finite tag {other}"),
                    });
                }
                Wire::Obj(
                    map.into_iter()
                        .map(|(k, v)| (k, Wire::from_json(v)))
                        .collect(),
                )
            }
        }
    }

    /// The JSON form, for inputs the crate reads as plain JSON (raw stored settings).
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

    pub fn get(&self, key: &str) -> &Wire {
        match self {
            Wire::Obj(map) => map.get(key).unwrap_or(&Wire::Null),
            _ => &Wire::Null,
        }
    }

    /// A member, or `None` when the oracle left it out (JSON drops `undefined`).
    pub fn opt(&self, key: &str) -> Option<&Wire> {
        match self {
            Wire::Obj(map) => map.get(key),
            _ => None,
        }
    }

    /// A member that may be absent or null, read as `T`.
    pub fn maybe<T: de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.opt(key)
            .filter(|value| !value.is_null())
            .map(Wire::read)
    }

    /// `number | null`: `None` for null.
    pub fn maybe_number(&self) -> Option<f64> {
        if self.is_null() {
            None
        } else {
            Some(self.num())
        }
    }

    /// `=== true`.
    pub fn is_true(&self) -> bool {
        matches!(self, Wire::Bool(true))
    }

    /// An object member's entries, or `None` when absent or null.
    pub fn members(&self, key: &str) -> Option<&BTreeMap<String, Wire>> {
        match self.opt(key) {
            Some(Wire::Obj(map)) => Some(map),
            None | Some(Wire::Null) => None,
            Some(other) => panic!("expected an object at {key}, got {other:?}"),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Wire::Null)
    }

    pub fn num(&self) -> f64 {
        match self {
            Wire::Num(n) => *n,
            other => panic!("expected a number, got {other:?}"),
        }
    }

    pub fn str(&self) -> &str {
        match self {
            Wire::Str(s) => s,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    pub fn arr(&self) -> &[Wire] {
        match self {
            Wire::Arr(items) => items,
            Wire::Null => &[],
            other => panic!("expected an array, got {other:?}"),
        }
    }

    /// Reads a typed value out of the wire.
    pub fn read<T: de::DeserializeOwned>(&self) -> T {
        match T::deserialize(self) {
            Ok(value) => value,
            Err(error) => panic!(
                "cannot read {}: {error}\n{self:?}",
                std::any::type_name::<T>()
            ),
        }
    }

    /// `JSON.stringify` drops undefined members; a `Wire` built from Rust drops `None`-skipped ones the same way,
    /// but an explicit `undefined` element of an array or a field the oracle wrote as `undefined` never appears.
    pub fn of<T: Serialize + ?Sized>(value: &T) -> Wire {
        value
            .serialize(WireSerializer)
            .expect("serializable output")
    }
}

/// Where two wires differ, or `None`. Numbers compare as doubles (NaN equals NaN, -0 equals 0),
/// objects as unordered maps.
pub fn diff(expected: &Wire, actual: &Wire, path: &str) -> Option<String> {
    match (expected, actual) {
        (Wire::Null, Wire::Null) => None,
        (Wire::Bool(a), Wire::Bool(b)) if a == b => None,
        (Wire::Num(a), Wire::Num(b)) if a == b || (a.is_nan() && b.is_nan()) => None,
        (Wire::Str(a), Wire::Str(b)) if a == b => None,
        (Wire::Arr(a), Wire::Arr(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}: length {} != {}", a.len(), b.len()));
            }
            a.iter()
                .zip(b)
                .enumerate()
                .find_map(|(i, (x, y))| diff(x, y, &format!("{path}[{i}]")))
        }
        (Wire::Obj(a), Wire::Obj(b)) => {
            for key in a.keys().chain(b.keys()) {
                let (x, y) = (a.get(key), b.get(key));
                match (x, y) {
                    (Some(x), Some(y)) => {
                        if let Some(found) = diff(x, y, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                    (Some(x), None) => {
                        return Some(format!("{path}.{key}: expected {x:?}, missing in Rust"));
                    }
                    (None, Some(y)) => {
                        return Some(format!("{path}.{key}: unexpected in Rust: {y:?}"));
                    }
                    (None, None) => {}
                }
            }
            None
        }
        _ => Some(format!("{path}: expected {expected:?}, Rust {actual:?}")),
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
