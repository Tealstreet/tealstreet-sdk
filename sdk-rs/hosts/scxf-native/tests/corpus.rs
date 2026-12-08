//! The native output for every corpus frame must equal what js/golden.mjs derived
//! from wire.mjs (`node sdk-rs/hosts/scxf-native/js/write-golden.mjs` rewrites it;
//! sdk-rs/harness/scxf-native-corpus.test.mjs fails when the two drift).
use safe_cex_scxf_native::{FrameError, Session, Status};

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let out = &self.bytes[self.at..self.at + n];
        self.at += n;
        out
    }
    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().unwrap())
    }
    fn u32(&mut self) -> usize {
        u32::from_le_bytes(self.take(4).try_into().unwrap()) as usize
    }
    fn blob(&mut self) -> &'a [u8] {
        let n = self.u32();
        self.take(n)
    }
}

#[test]
fn native_output_matches_the_js_reader_on_the_corpus() {
    let bytes = include_bytes!("fixtures/corpus.bin");
    let mut cursor = Cursor { bytes, at: 0 };
    let frames: Vec<&[u8]> = (0..cursor.u32()).map(|_| cursor.blob()).collect();
    let mut decoded = 0;
    for (index, frame) in frames.iter().enumerate() {
        // A fresh session per frame: the corpus pins decoding, not the cache.
        let mut session = Session::new();
        let accepted = cursor.u8() == 1;
        let results = session.decode(frame);
        if !accepted {
            assert_eq!(results.err(), Some(FrameError), "frame {index} must refuse");
            continue;
        }
        let results = results
            .unwrap_or_else(|_| panic!("frame {index} must parse"))
            .to_vec();
        let expected = usize::from(cursor.u8());
        assert_eq!(results.len(), expected, "frame {index} section count");
        for result in results {
            let kind = cursor.u16();
            let status = cursor.u8();
            let json = cursor.blob();
            let patches = cursor.blob();
            assert_eq!(result.kind, kind, "frame {index} kind");
            assert_eq!(result.status, status, "frame {index} kind {kind} status");
            if status != Status::Decoded as u8 {
                continue;
            }
            let arena = session.arena();
            let own_json = &arena[result.json_offset as usize..][..result.json_len as usize];
            let own_patches = &arena[result.patch_offset as usize..][..result.patch_len as usize];
            assert_eq!(
                std::str::from_utf8(own_json).unwrap(),
                std::str::from_utf8(json).unwrap(),
                "frame {index} kind {kind} JSON"
            );
            assert_eq!(own_patches, patches, "frame {index} kind {kind} patches");
            decoded += 1;
        }
    }
    assert_eq!(cursor.at, bytes.len());
    assert!(decoded > 40, "the corpus decodes {decoded} sections");
}
