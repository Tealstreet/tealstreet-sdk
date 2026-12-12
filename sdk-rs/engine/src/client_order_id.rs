//! Prefix continuity for independently minted bracket identities.

/// Keep a caller's namespace while retaining a fresh random suffix and the child's native length.
/// Hex cloids retain eight hex prefix digits; other ASCII IDs retain at most eight characters.
/// The entry still carries the caller ID verbatim, and each child has its own identity.
pub fn inherit_prefix(parent: Option<&str>, minted: String) -> String {
    let Some(parent) = parent.filter(|id| id.is_ascii()) else {
        return minted;
    };
    let prefix_len = if parent.starts_with("0x") { 10 } else { 8 };
    let keep = prefix_len
        .min(parent.len())
        .min(minted.len().saturating_sub(1));
    if keep == 0 || !minted.is_ascii() {
        return minted;
    }
    format!("{}{}", &parent[..keep], &minted[keep..])
}

#[cfg(test)]
mod tests {
    use super::inherit_prefix;

    #[test]
    fn keeps_hex_format_and_a_fresh_96_bit_suffix() {
        let parent = "0x74736173111111111111111111111111";
        let minted = "0x22222222333333334444444455555555".to_owned();
        assert_eq!(
            inherit_prefix(Some(parent), minted),
            "0x74736173333333334444444455555555"
        );
    }

    #[test]
    fn keeps_an_ascii_namespace_without_length_growth() {
        let minted = "abcdefghijklmnopqrstu".to_owned();
        assert_eq!(
            inherit_prefix(Some("tsasl1234567890123456"), minted.clone()),
            "tsasl123ijklmnopqrstu"
        );
        assert_eq!(inherit_prefix(None, minted.clone()), minted);
    }

    #[test]
    fn leaves_non_ascii_and_absent_namespaces_unchanged() {
        assert_eq!(
            inherit_prefix(Some("名前"), "abcdefghijklmnop".into()),
            "abcdefghijklmnop"
        );
        assert_eq!(inherit_prefix(None, "short".into()), "short");
    }
}
