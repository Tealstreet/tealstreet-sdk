use safe_cex_symbols::{convert_symbol, from_binance, parse_binance_symbol, to_binance};
use serde_json::{Value, json};
#[test]
#[ignore = "runs current TypeScript symbol converter across all exchange pairs"]
fn symbol_conversion_typescript_differential() {
    let output = std::process::Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/p4_symbols_oracle.cjs"
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let corpus: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(corpus["symbols"], 21);
    assert_eq!(corpus["names"], 49);
    let rows = corpus["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 52500);
    for row in rows {
        let s = row["symbol"].as_str().unwrap();
        let from = row["from"].as_str();
        let actual = match row["op"].as_str().unwrap() {
            "parseBinanceSymbol" => {
                let (base, quote) = parse_binance_symbol(s);
                json!({"base":base,"quote":quote})
            }
            "toBinance" => json!(to_binance(s, from.unwrap())),
            "fromBinance" => json!(from_binance(s, from.unwrap())),
            "convertSymbol" => {
                json!(convert_symbol(
                    s,
                    from.unwrap(),
                    row["to"].as_str().unwrap()
                ))
            }
            _ => unreachable!(),
        };
        assert_eq!(actual, row["expected"], "{row}");
    }
}
