//! How a grid's saved copy travels. A client sends it back in one message of at most 64 KB, and
//! a busy grid of 50 levels has hundreds of orders: as plain JSON it does not fit, and a copy
//! that can't be sent back leaves its part fills without a stop.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

/// The most a copy may unpack to, so that a client can't have the server fill its memory.
const UNPACKED_MAX: usize = 2 * 1024 * 1024;
/// Low: this runs for every change that is published.
const LEVEL: u8 = 1;

/// `revision` stays readable, because a device keeps the copy with the higher one.
pub fn pack(saved: &Value) -> Value {
    let bytes = miniz_oxide::deflate::compress_to_vec(saved.to_string().as_bytes(), LEVEL);
    json!({"revision": saved["revision"], "packed": STANDARD.encode(bytes)})
}

/// `None` for anything [`pack`] did not write.
pub fn unpack(saved: &Value) -> Option<Value> {
    let bytes = STANDARD.decode(saved["packed"].as_str()?).ok()?;
    let text = miniz_oxide::inflate::decompress_to_vec_with_limit(&bytes, UNPACKED_MAX).ok()?;
    let copy: Value = serde_json::from_slice(&text).ok()?;
    // The device chose this copy by the revision it could read.
    (copy["revision"] == saved["revision"]).then_some(copy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_comes_back_as_it_was_and_a_changed_one_is_not_read() {
        let copy = json!({"revision": 3, "orders": [[1, {"price": 0.1, "filled": 1.0}]]});
        let packed = pack(&copy);
        assert_eq!(packed["revision"], 3);
        assert_eq!(unpack(&packed), Some(copy.clone()));
        for (field, value) in [
            ("revision", json!(4)),
            ("packed", json!("not a copy")),
            ("packed", Value::Null),
        ] {
            let mut changed = packed.clone();
            changed[field] = value;
            assert_eq!(unpack(&changed), None, "{field}");
        }
        assert_eq!(unpack(&copy), None);
    }

    #[test]
    fn a_copy_that_unpacks_to_too_much_is_not_read() {
        let huge = json!({"revision": 1, "detail": "a".repeat(UNPACKED_MAX)});
        let packed = pack(&huge);
        assert!(packed.to_string().len() < 64 * 1024);
        assert_eq!(unpack(&packed), None);
    }
}
