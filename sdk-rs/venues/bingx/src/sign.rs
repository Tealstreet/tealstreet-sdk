//! Sorted HMAC query signing; POST parameters retain their native JSON types.
#[path = "sign/dispatch.rs"]
pub mod dispatch;
#[path = "sign/timestamp.rs"]
pub(crate) mod timestamp;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::url::encode;
use safe_cex_engine::{Method, num};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone)]
pub struct Credentials {
    pub read: Option<safe_cex_engine::signing::Identity>,
    pub primary: safe_cex_engine::signing::Identity,
}
impl Credentials {
    pub fn identity(&self, method: Method) -> &safe_cex_engine::signing::Identity {
        self.read
            .as_ref()
            .filter(|_| method == Method::Get)
            .unwrap_or(&self.primary)
    }
}

#[derive(Clone)]
enum Param {
    Text(String),
    Number(f64),
    Integer(u64),
    Boolean(bool),
}

/// A number goes on the wire as the same text the signature covers: serde would
/// write 1.0 where the signed query says 1.
impl Serialize for Param {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Number(_) => serde_json::value::RawValue::from_string(self.text())
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer),
            Self::Integer(value) => serializer.serialize_u64(*value),
            Self::Boolean(value) => serializer.serialize_bool(*value),
        }
    }
}

impl Param {
    fn text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Number(n) => num::format(*n),
            Self::Integer(n) => n.to_string(),
            Self::Boolean(b) => b.to_string(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Params(BTreeMap<String, Param>);

pub type RequestParts = (String, Vec<(&'static str, String)>, Option<String>);

/// Native public transport bytes, shared with managed unsigned intent. API-key
/// and signature material are deliberately absent from this static declaration.
/// Only a POST has a body: BingX binds a DELETE that declares JSON from its empty
/// body and answers 109400 (TEALSTREET-NEXT-EK1), so bodyless methods declare none.
pub fn unsigned_headers(method: Method) -> &'static [(&'static str, &'static str)] {
    if method == Method::Post {
        &[
            ("X-SOURCE-KEY", "Tealstreet"),
            ("Content-Type", "application/json"),
        ]
    } else {
        &[("X-SOURCE-KEY", "Tealstreet")]
    }
}

impl Params {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
    pub(crate) fn text_value(&self, key: &str) -> Option<&str> {
        match self.0.get(key) {
            Some(Param::Text(value)) => Some(value),
            _ => None,
        }
    }
    pub(crate) fn number_value(&self, key: &str) -> Option<f64> {
        match self.0.get(key) {
            Some(Param::Number(value)) => Some(*value),
            _ => None,
        }
    }
    pub fn new() -> Self {
        Self::default()
    }
    pub fn str(mut self, name: &str, value: &str) -> Self {
        self.0.insert(name.into(), Param::Text(value.into()));
        self
    }
    pub fn num(mut self, name: &str, value: f64) -> Self {
        self.0.insert(name.into(), Param::Number(value));
        self
    }
    pub fn integer(mut self, name: &str, value: u64) -> Self {
        self.0.insert(name.into(), Param::Integer(value));
        self
    }
    pub fn boolean(mut self, name: &str, value: bool) -> Self {
        self.0.insert(name.into(), Param::Boolean(value));
        self
    }
    /// A millisecond time field. BingX answers 109400 to a fractional one, and
    /// calibrated protocol time carries a fraction, so floor it once here.
    pub fn time(self, name: &str, ms: f64) -> Self {
        self.num(name, safe_cex_engine::time::wire_stamp_ms(ms))
    }
    pub fn opt_time(self, name: &str, ms: Option<f64>) -> Self {
        match ms {
            Some(ms) => self.time(name, ms),
            None => self,
        }
    }
    pub fn opt_num(self, name: &str, value: Option<f64>) -> Self {
        match value {
            Some(value) => self.num(name, value),
            None => self,
        }
    }
    pub fn opt_str(self, name: &str, value: Option<&str>) -> Self {
        match value {
            Some(value) => self.str(name, value),
            None => self,
        }
    }
    fn query(&self) -> String {
        self.0
            .iter()
            .map(|(key, value)| format!("{}={}", encode(key), encode(&value.text())))
            .collect::<Vec<_>>()
            .join_with("&")
    }
    /// Native wire shape, shared by legacy construction and dispatch recipes.
    pub(crate) fn render(
        self,
        method: Method,
        path: &str,
        mut headers: Vec<(&'static str, String)>,
    ) -> RequestParts {
        headers.extend(
            unsigned_headers(method)
                .iter()
                .filter(|(name, _)| *name == "Content-Type")
                .map(|&(name, value)| (name, value.into())),
        );
        let url = format!("{}{path}", crate::paths::REST);
        if method == Method::Post {
            let body = (!self.0.is_empty())
                .then(|| serde_json::to_string(&self.0).expect("finite request parameters"));
            (url, headers, body)
        } else {
            let query = self.query();
            (
                if query.is_empty() {
                    url
                } else {
                    format!("{url}?{query}")
                },
                headers,
                None,
            )
        }
    }
}

/// The rendered request with its signature as the last parameter.
pub(crate) fn with_signature_last(
    method: Method,
    url: String,
    body: Option<String>,
    signature: &str,
) -> (String, Option<String>) {
    if method != Method::Post {
        return (format!("{url}&signature={signature}"), body);
    }
    let body = body.map(|json| {
        let open = json.strip_suffix('}').unwrap_or(&json);
        format!(r#"{open},"signature":"{signature}"}}"#)
    });
    (url, body)
}

/// Listen-key requests carry only the API key; every other path is signed.
pub fn signs(path: &str) -> bool {
    path != "/openApi/user/auth/userDataStream"
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn bodyless_requests_declare_no_content_type() {
        for method in [Method::Get, Method::Put, Method::Delete] {
            assert_eq!(
                unsigned_headers(method),
                &[("X-SOURCE-KEY", "Tealstreet")],
                "{method:?}"
            );
            let (_, headers, body) =
                Params::new()
                    .str("orderId", "1")
                    .render(method, "/x", Vec::new());
            assert!(headers.is_empty(), "{method:?}: {headers:?}");
            assert!(body.is_none());
        }
    }

    #[test]
    fn post_headers_keep_the_existing_json_media_type() {
        assert_eq!(
            unsigned_headers(Method::Post),
            &[
                ("X-SOURCE-KEY", "Tealstreet"),
                ("Content-Type", "application/json"),
            ]
        );
    }

    #[test]
    fn a_post_body_carries_the_numbers_the_signature_covers() {
        let params = Params::new()
            .num("quantity", 1.0)
            .num("price", 0.0000001)
            .integer("timestamp", 1_700_000_000_000);
        let signed = params.query();
        let (_, _, body) = params.render(Method::Post, "/x", Vec::new());
        assert_eq!(
            body.as_deref(),
            Some(r#"{"price":0.0000001,"quantity":1,"timestamp":1700000000000}"#)
        );
        assert_eq!(signed, "price=0.0000001&quantity=1&timestamp=1700000000000");
    }
}
