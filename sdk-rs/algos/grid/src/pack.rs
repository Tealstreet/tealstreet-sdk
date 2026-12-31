//! How a grid's saved copy travels. A client sends it back in one message of at most 64 KB, and
//! a busy grid of 50 levels has hundreds of orders: as plain JSON it does not fit, and a copy
//! that can't be sent back leaves its part fills without a stop.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use miniz_oxide::inflate::{TINFLStatus, decompress_to_vec_with_limit};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The most that all the copies of one message may unpack to, so that a client can't have the
/// server fill its memory. The busiest grid the tests build takes about a quarter of it.
pub const UNPACKED_MAX: usize = 1024 * 1024;
/// Low: this runs for every change that is published.
const LEVEL: u8 = 1;

/// `revision` stays readable, because a device keeps the copy with the higher one.
pub fn pack(saved: &Value) -> Value {
    let bytes = miniz_oxide::deflate::compress_to_vec(saved.to_string().as_bytes(), LEVEL);
    json!({"revision": saved["revision"], "packed": STANDARD.encode(bytes)})
}

/// The copy is larger than what was left for it.
#[derive(Debug, PartialEq)]
pub struct TooLarge;

/// `Ok(None)` for anything [`pack`] did not write. `left` is what the message may still unpack
/// to, and is lowered by what this copy took. It is read straight into `T`, so what it takes in
/// memory stays in proportion to that. The caller compares its revision with the outer one.
pub fn unpack<T: DeserializeOwned>(saved: &Value, left: &mut usize) -> Result<Option<T>, TooLarge> {
    let packed = saved["packed"].as_str();
    let Some(bytes) = packed.and_then(|packed| STANDARD.decode(packed).ok()) else {
        return Ok(None);
    };
    let text = match decompress_to_vec_with_limit(&bytes, *left) {
        Ok(text) => text,
        Err(error) if error.status == TINFLStatus::HasMoreOutput => return Err(TooLarge),
        Err(_) => return Ok(None),
    };
    *left -= text.len();
    Ok(serde_json::from_slice(&text).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_comes_back_as_it_was_and_a_changed_one_is_not_read() {
        let copy = json!({"revision": 3, "orders": [[1, {"price": 0.1, "filled": 1.0}]]});
        let packed = pack(&copy);
        assert_eq!(packed["revision"], 3);
        let read = |saved: &Value| unpack::<Value>(saved, &mut UNPACKED_MAX.clone());
        assert_eq!(read(&packed), Ok(Some(copy.clone())));
        for (field, value) in [("packed", json!("not a copy")), ("packed", Value::Null)] {
            let mut changed = packed.clone();
            changed[field] = value;
            assert_eq!(read(&changed), Ok(None), "{field}");
        }
        assert_eq!(read(&copy), Ok(None));
    }

    #[test]
    fn copies_share_what_a_message_may_unpack_to() {
        let packed = pack(&json!({"revision": 1, "detail": "a".repeat(UNPACKED_MAX / 2)}));
        assert!(packed.to_string().len() < 64 * 1024);
        let mut left = UNPACKED_MAX;
        assert!(unpack::<Value>(&packed, &mut left).unwrap().is_some());
        assert_eq!(unpack::<Value>(&packed, &mut left), Err(TooLarge));
    }
}
