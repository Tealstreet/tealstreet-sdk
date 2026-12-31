//! TS: autoStopClientOrderId.ts. The durable namespace auto stop loss tags its own stops with, so a
//! reload, another tab or another device still knows the stop is its own.

/// `"tsas"` in Hyperliquid's lowercase hex cloid format.
pub const AUTO_STOP_CLOID_PREFIX: &str = "0x74736173";
pub const AUTO_STOP_CLIENT_ID_PREFIX: &str = "tsasl";

fn all_bytes(text: &str, valid: impl Fn(u8) -> bool) -> bool {
    text.bytes().all(valid)
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// TS: isAutoStopClientOrderId. `^0x74736173[0-9a-f]{24}$` or `^tsasl[A-Za-z0-9]{12,31}$`.
pub fn is_auto_stop_client_order_id(value: Option<&str>) -> bool {
    let Some(value) = value else { return false };
    if let Some(rest) = value.strip_prefix(AUTO_STOP_CLOID_PREFIX)
        && rest.len() == 24
        && all_bytes(rest, lower_hex)
    {
        return true;
    }
    value
        .strip_prefix(AUTO_STOP_CLIENT_ID_PREFIX)
        .is_some_and(|rest| {
            (12..=31).contains(&rest.len()) && all_bytes(rest, |b| b.is_ascii_alphanumeric())
        })
}

/// TS: tagAutoStopClientOrderId. Keeps the minted length and alphabet; other formats are untagged.
pub fn tag_auto_stop_client_order_id(minted: Option<&str>) -> Option<String> {
    let minted = minted?;
    if let Some(hex) = minted.strip_prefix("0x")
        && hex.len() == 32
        && all_bytes(hex, lower_hex)
    {
        return Some(format!(
            "{AUTO_STOP_CLOID_PREFIX}{}",
            &minted[AUTO_STOP_CLOID_PREFIX.len()..]
        ));
    }
    if let Some(rest) = minted.strip_prefix("ts")
        && (15..=34).contains(&rest.len())
        && all_bytes(rest, |b| b.is_ascii_alphanumeric())
    {
        return Some(format!(
            "{AUTO_STOP_CLIENT_ID_PREFIX}{}",
            &minted[AUTO_STOP_CLIENT_ID_PREFIX.len()..]
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // TS: autoStopClientOrderId.test.ts — tags keep length and alphabet; unsupported formats stay untagged.
    #[test]
    fn tags_and_recognises_both_namespaces() {
        let hl = format!("0x{}", "a".repeat(32));
        let tagged = tag_auto_stop_client_order_id(Some(&hl)).unwrap();
        assert_eq!(tagged.len(), hl.len());
        assert!(tagged.starts_with(AUTO_STOP_CLOID_PREFIX));
        assert!(is_auto_stop_client_order_id(Some(&tagged)));
        let alnum = format!("ts{}", "Ab1".repeat(6));
        let tagged = tag_auto_stop_client_order_id(Some(&alnum)).unwrap();
        assert_eq!(tagged.len(), alnum.len());
        assert!(is_auto_stop_client_order_id(Some(&tagged)));
        assert_eq!(tag_auto_stop_client_order_id(Some("123456789")), None);
        assert_eq!(tag_auto_stop_client_order_id(None), None);
        assert!(!is_auto_stop_client_order_id(Some(&hl)));
        assert!(!is_auto_stop_client_order_id(Some("tsasl123")));
        assert!(!is_auto_stop_client_order_id(Some(&format!(
            "0x74736173{}",
            "A".repeat(24)
        ))));
    }
}
