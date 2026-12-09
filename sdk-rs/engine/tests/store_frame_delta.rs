//! TEAL-406: revision-2 native sections rebuild the revision-1 table byte for
//! byte in the app-side decoder (hosts/scxf-native), over the burst corpus at
//! 1x, 5x and 10x, including re-sorts, removals, shape changes and a sequence gap.
#[path = "../examples/scxf_delta_corpus/corpus.rs"]
mod corpus;

use safe_cex_engine::store_frame_wire::delta::SectionDeltas;
use safe_cex_engine::wire::sections;
use safe_cex_scxf_native::{FIRST_KIND, LAST_KIND, SectionResult, Session, Status};

fn json(session: &Session, result: &SectionResult) -> Vec<u8> {
    let arena = session.arena();
    let mut out = arena[result.json_offset as usize..][..result.json_len as usize].to_vec();
    out.extend_from_slice(&arena[result.patch_offset as usize..][..result.patch_len as usize]);
    out
}

fn native(frame: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    sections(frame).filter(|(kind, _)| (FIRST_KIND..=LAST_KIND).contains(kind))
}

#[test]
fn patches_rebuild_every_full_table_byte_for_byte() {
    for speed in [1, 5, 10] {
        let corpus = corpus::corpus(corpus::TORTURE, speed, 200);
        let mut session = Session::new();
        let (mut full_bytes, mut delta_bytes, mut patched) = (0, 0, 0);
        for (n, (full, delta)) in corpus.full.iter().zip(&corpus.delta).enumerate() {
            full_bytes += full.len();
            delta_bytes += delta.len();
            patched += sections(delta)
                .filter(|(_, payload)| u32::from_le_bytes(payload[4..8].try_into().unwrap()) != 0)
                .count();
            let results = session.decode(delta).unwrap().to_vec();
            let mut whole = Session::new();
            let expected = whole.decode(full).unwrap().to_vec();
            assert_eq!(results.len(), expected.len(), "{speed}x frame {n}");
            for (result, expected) in results.iter().zip(&expected) {
                assert_eq!(
                    result.status,
                    Status::Decoded as u8,
                    "{speed}x frame {n} kind {}",
                    result.kind
                );
                assert_eq!(
                    json(&session, result),
                    json(&whole, expected),
                    "{speed}x frame {n} kind {}",
                    result.kind
                );
            }
            for (kind, payload) in native(full) {
                assert_eq!(
                    session.held(kind).as_deref(),
                    Some(payload),
                    "{speed}x frame {n} kind {kind} bytes"
                );
            }
        }
        assert!(patched > 1000, "{speed}x patched {patched} sections");
        assert!(
            delta_bytes * 2 < full_bytes,
            "{speed}x: {delta_bytes} of {full_bytes} bytes"
        );
    }
}

#[test]
fn a_gap_refuses_every_patch_until_a_whole_section() {
    let corpus = corpus::corpus(corpus::TORTURE, 5, 40);
    let mut session = Session::new();
    for delta in &corpus.delta[..10] {
        assert!(
            session
                .decode(delta)
                .unwrap()
                .iter()
                .all(|r| r.status == Status::Decoded as u8)
        );
    }
    // Frame 10 never arrives: every patched section after it is refused, and
    // stays refused, rather than applied to the wrong table.
    for delta in &corpus.delta[11..14] {
        let results = session.decode(delta).unwrap().to_vec();
        for result in results {
            let (_, payload) = sections(delta)
                .find(|(kind, _)| *kind == result.kind)
                .unwrap();
            let whole = u32::from_le_bytes(payload[4..8].try_into().unwrap()) == 0;
            assert_eq!(
                result.status == Status::Decoded as u8,
                whole,
                "kind {}",
                result.kind
            );
        }
    }
    // The snapshot: a new connection baseline starts with whole sections.
    session.reset();
    let mut deltas = SectionDeltas::new();
    for (n, full) in corpus.full[14..].iter().enumerate() {
        let delta = deltas.rewrite(full).unwrap();
        let results = session.decode(&delta).unwrap().to_vec();
        assert!(
            results.iter().all(|r| r.status == Status::Decoded as u8),
            "frame {n}"
        );
        for (kind, payload) in native(full) {
            assert_eq!(session.held(kind).as_deref(), Some(payload));
        }
    }
}

#[test]
fn malformed_patches_refuse_without_touching_other_kinds() {
    let corpus = corpus::corpus(corpus::SMALL, 1, 3);
    let mut session = Session::new();
    session.decode(&corpus.delta[0]).unwrap();
    let mut bad = corpus.delta[1].clone();
    // Corrupt the first patched section's version base.
    let (offset, _) = {
        let mut at = 16;
        let mut found = None;
        for _ in 0..u16::from_le_bytes([bad[6], bad[7]]) {
            let length = u32::from_le_bytes(bad[at + 4..at + 8].try_into().unwrap()) as usize;
            let base = u32::from_le_bytes(bad[at + 12..at + 16].try_into().unwrap());
            if found.is_none() && base != 0 {
                found = Some((at, length));
            }
            at += 8 + length;
        }
        found.unwrap()
    };
    let kind = u16::from_le_bytes([bad[offset], bad[offset + 1]]);
    bad[offset + 12..offset + 16].copy_from_slice(&77u32.to_le_bytes());
    let results = session.decode(&bad).unwrap().to_vec();
    for result in &results {
        assert_eq!(
            result.status == Status::Error as u8,
            result.kind == kind,
            "kind {}",
            result.kind
        );
    }
    assert!(session.held(kind).is_none());
}

#[test]
fn the_committed_cross_decoder_fixture_is_current() {
    let committed = include_bytes!("../../hosts/scxf-native/tests/fixtures/delta-corpus.bin");
    let current = corpus::write(&corpus::corpus(corpus::SMALL, 5, 30));
    assert!(
        committed.as_slice() == current.as_slice(),
        "run: cargo run --manifest-path sdk-rs/Cargo.toml -p safe-cex-engine --example scxf_delta_corpus -- sdk-rs/hosts/scxf-native/tests/fixtures/delta-corpus.bin 5 30 small"
    );
}

#[test]
fn decoding_the_same_patched_frame_again_gives_the_same_text() {
    let corpus = corpus::corpus(corpus::SMALL, 1, 3);
    let mut session = Session::new();
    session.decode(&corpus.delta[0]).unwrap();
    let once: Vec<Vec<u8>> = {
        let results = session.decode(&corpus.delta[1]).unwrap().to_vec();
        results
            .iter()
            .map(|result| json(&session, result))
            .collect()
    };
    let results = session.decode(&corpus.delta[1]).unwrap().to_vec();
    let again: Vec<Vec<u8>> = results
        .iter()
        .map(|result| json(&session, result))
        .collect();
    assert_eq!(once, again);
    assert!(
        session
            .decode(&corpus.delta[2])
            .unwrap()
            .iter()
            .all(|r| r.status == Status::Decoded as u8)
    );
}
