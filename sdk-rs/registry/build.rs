mod build_support;

fn main() {
    let source = "../../packages/safe-cex/src/exchanges/rust/construction-rules.json";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-changed=../artifact-census.json");
    let json = std::fs::read_to_string(source).expect("read shared construction rules");
    let table = build_support::generate(&json).expect("valid shared construction rules");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    std::fs::write(output.join("construction_rules.rs"), table).expect("write construction rules");

    std::fs::write(
        output.join("builder_fee_rules.rs"),
        builder_fee_rules(&json),
    )
    .expect("write builder-fee rules");
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeRules {
    modes: FeeModes,
    venues: std::collections::BTreeMap<String, FeeKind>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeModes {
    trading: [FeeSelector; 2],
    public: [FeeSelector; 2],
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum FeeSelector {
    Venue,
    None,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum FeeKind {
    AsterDex,
    Grvt,
    Hyperliquid,
    Lighter,
}

fn builder_fee_rules(json: &str) -> String {
    use std::fmt::Write as _;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ConstructionRules {
        builder_fee: FeeRules,
    }

    let rules = serde_json::from_str::<ConstructionRules>(json)
        .expect("valid shared builder-fee rules")
        .builder_fee;
    let mut code = String::from(
        "fn apply_venue_rule(mode: AccountMode, exempt: bool) -> bool { let selectors = match mode {",
    );
    for (mode, selectors) in [
        ("Trading", rules.modes.trading),
        ("Public", rules.modes.public),
    ] {
        let selectors = selectors.map(|selector| matches!(selector, FeeSelector::Venue));
        write!(code, "AccountMode::{mode} => {selectors:?},").unwrap();
    }
    code.push_str("}; selectors[usize::from(exempt)] } fn venue_fee_kind(venue: &str) -> BuilderFeeKind { match venue {");
    for (venue, kind) in rules.venues {
        write!(code, "{venue:?} => BuilderFeeKind::{kind:?},").unwrap();
    }
    code.push_str("_ => BuilderFeeKind::None, } }");
    code
}
