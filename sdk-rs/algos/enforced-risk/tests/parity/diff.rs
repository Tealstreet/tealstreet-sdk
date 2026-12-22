//! How the parity suites compare an oracle's answer with the crate's.

use safe_cex_enforced_risk::js::wire::Wire;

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
