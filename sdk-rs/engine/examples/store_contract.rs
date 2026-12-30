use safe_cex_engine::{
    ingest::{self, IngestState},
    model::{Balance, MarginType},
    store::{MarketSetting, Store},
    wire::{FrameWriter, section},
};
use serde_json::{Value, json};
use std::{fs, path::Path};

fn frame(store: &Store) -> Vec<u8> {
    let mut writer = FrameWriter::new(vec![], 1.0);
    store.write(&store.everything(), &mut writer);
    writer.finish()
}

/// `frame` without the named sections, as a split route delivers it.
fn without(frame: &[u8], kinds: &[u16]) -> Vec<u8> {
    let (mut kept, mut count, mut at) = (frame[..16].to_vec(), 0u16, 16);
    while at < frame.len() {
        let kind = u16::from_le_bytes([frame[at], frame[at + 1]]);
        let length = u32::from_le_bytes(frame[at + 4..at + 8].try_into().expect("four bytes"));
        let end = at + 8 + length as usize;
        if !kinds.contains(&kind) {
            kept.extend_from_slice(&frame[at..end]);
            count += 1;
        }
        at = end;
    }
    kept[6..8].copy_from_slice(&count.to_le_bytes());
    kept
}

/// Frames in order, each with what this engine's reader proves about positions after it.
fn position_proof() -> Result<Value, Box<dyn std::error::Error>> {
    let mut source = Store::default();
    source.set_balance(Balance::default());
    source.set_orders(vec![]);
    source.set_positions(vec![]);
    source.reconcile_positions_except(true, &["NEW-PERP".to_owned()]);
    let named = frame(&source);
    source.reconcile_positions(true);
    let whole = frame(&source);
    let proof = [section::STATUS, section::POSITIONS_COMPLETE_EXCEPT];
    let steps = [
        ("a list that misses one symbol", true, named.clone()),
        ("a table alone", false, without(&named, &proof)),
        ("the list again", false, named.clone()),
        (
            "its STATUS alone",
            false,
            without(&named, &[section::POSITIONS]),
        ),
        (
            "a table and names without STATUS",
            false,
            without(&named, &[section::STATUS]),
        ),
        ("a whole list", false, whole.clone()),
        ("a table alone after it", false, without(&whole, &proof)),
        ("the list once more", false, named.clone()),
        (
            "a STATUS without the names",
            false,
            without(&named, &[section::POSITIONS_COMPLETE_EXCEPT]),
        ),
    ];
    let (mut target, mut state) = (Store::default(), IngestState::default());
    let mut rows = Vec::new();
    for (step, snapshot, bytes) in steps {
        ingest::parse(&bytes)
            .and_then(|read| ingest::apply(&mut target, &mut state, &read, snapshot))
            .map_err(|error| error.0)?;
        rows.push(json!({
            "step": step,
            "snapshot": snapshot,
            "frame": bytes,
            "positionsComplete": target.positions_complete(),
            "positionsCompleteExcept": target.positions_complete_except(),
        }));
    }
    Ok(rows.into())
}

fn write(name: &str, fixture: String) -> Result<(), Box<dyn std::error::Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    if std::env::args().any(|arg| arg == "--check") {
        assert_eq!(fs::read_to_string(path)?, fixture);
    } else {
        fs::write(path, fixture)?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = Store::default();
    let empty = frame(&store);
    store.set_balance(Balance::default());
    for _ in 0..2 {
        store.set_orders(vec![]);
    }
    for _ in 0..3 {
        store.set_positions(vec![]);
    }
    store.set_hedged(true);
    store.set_latency(0.0);
    store.replace_settings([
        (
            "BTCUSDT",
            MarketSetting {
                leverage: 20.0,
                buy_leverage: Some(15.0),
                sell_leverage: Some(30.0),
                margin_type: Some(MarginType::Cross),
            },
        ),
        (
            "ZERO",
            MarketSetting {
                leverage: 0.0,
                ..MarketSetting::default()
            },
        ),
        ("UNKNOWN", MarketSetting::default()),
        (
            "FALLBACK",
            MarketSetting {
                leverage: 7.0,
                buy_leverage: Some(f64::NAN),
                ..MarketSetting::default()
            },
        ),
    ]);
    let ready = frame(&store);
    store.replace_settings(std::iter::empty());
    let cleared = frame(&store);
    let fixture =
        serde_json::to_string_pretty(&json!({"empty":empty,"ready":ready,"cleared":cleared}))?
            + "\n";
    write("store-frames.json", fixture)?;
    write(
        "position-proof-frames.json",
        serde_json::to_string(&position_proof()?)? + "\n",
    )
}
