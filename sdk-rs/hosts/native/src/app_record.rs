//! The account record as the server gives it to apps. A phone app can be older than the server, so the
//! record names no value that an app people can still install doesn't know (TEAL-1307).
use safe_cex_engine::wire::{section, sections};
use safe_cex_engine::{Capabilities, Engine, PositionHistory, Venue};

/// An engine in the browser keeps the values this replaces: its page and reader ship together.
pub(crate) fn app_capabilities(engine: Capabilities) -> Capabilities {
    Capabilities {
        position_history: match engine.position_history {
            // Older apps know only `Bybit`, which reads the same rows.
            PositionHistory::BybitLifecycles => PositionHistory::Bybit,
            known => known,
        },
        ..engine
    }
}

/// The engine's snapshot frame, with the capabilities the server names to apps.
pub fn app_snapshot_frame<V: Venue>(engine: &mut Engine<V>, now: f64) -> Vec<u8> {
    let mut frame = engine.snapshot_frame(now).to_vec();
    let history = app_capabilities(engine.capabilities()).position_history as u32;
    let mut at = 16;
    let enums = sections(&frame).find_map(|(kind, payload)| {
        let start = at + 8;
        at = start + payload.len();
        (kind == section::CAPABILITIES).then_some(start + 4)
    });
    if let Some(at) = enums {
        // `positionHistory` is bits 20 to 23 of the record's second word (`Capabilities::write`).
        let word = u32::from_le_bytes(frame[at..at + 4].try_into().expect("four bytes"));
        let word = word & !(0xf << 20) | history << 20;
        frame[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    frame
}

#[cfg(all(test, feature = "venues"))]
mod tests {
    use super::*;

    struct Histories;
    impl safe_cex_venues::Visit for Histories {
        type Output = (PositionHistory, u32, bool);
        fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) -> Self::Output {
            let own = engine.snapshot_frame(1.0).to_vec();
            let sent = app_snapshot_frame(&mut engine, 1.0);
            let word = |frame: &[u8]| {
                let (_, record) = sections(frame)
                    .find(|(kind, _)| *kind == section::CAPABILITIES)
                    .unwrap();
                u32::from_le_bytes(record[4..8].try_into().unwrap())
            };
            // Nothing but this one value differs from the engine's own frame.
            assert_eq!(word(&own) & !(0xf << 20), word(&sent) & !(0xf << 20));
            let changed = own.iter().zip(&sent).filter(|(a, b)| a != b).count();
            assert_eq!(own.len(), sent.len());
            let named = app_capabilities(engine.capabilities()).position_history;
            assert_eq!(word(&sent) >> 20 & 0xf, named as u32);
            (named, word(&own) >> 20 & 0xf, changed == 1)
        }
    }

    #[test]
    fn apps_get_the_bybit_history_reader_every_installed_app_knows() {
        use PositionHistory::{Bybit, Okx, Unsupported};
        for (venue, named, own, changed) in [
            ("bybit", Bybit, 8, true),
            ("bybitdemo", Bybit, 3, false),
            ("hyrotrader", Bybit, 3, false),
            ("bybitinverse", Unsupported, 0, false),
            ("bybitspot", Unsupported, 0, false),
            ("paper", Unsupported, 0, false),
            ("okx", Okx, 4, false),
        ] {
            let options = serde_json::json!({ "publicDataOnly": true, "endpoints": (venue == "hyrotrader").then(|| serde_json::json!({
                "rest": "https://hyro.test", "publicWs": "wss://hyro.test/public", "privateWs": "wss://hyro.test/private",
            })) });
            let options = serde_json::from_value(options).unwrap();
            let entropy = safe_cex_engine::test_support::seeded_entropy(17);
            let got = safe_cex_venues::build(venue, options, Some(entropy), Histories);
            let got = got.unwrap_or_else(|error| panic!("{venue}: {}", error.message));
            assert_eq!(got, (named, own, changed), "{venue}");
        }
    }
}
