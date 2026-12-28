//! Decodes the native UI sections `safe_cex_engine::store_frame_wire` encodes
//! (26..=33 and 39) into JSON text, for app hosts whose JSON parser is native (Hermes
//! `JSON.parse`, JSI `Value::createFromJsonUtf8`). The engine's frame ingest skips
//! these sections. This crate has no dependencies, so tealstreet-mobile's
//! `yarn sync` carries its sources without the engine; engine/tests/store_frame_json.rs
//! round-trips the engine's encoder through it.

#![allow(clippy::missing_safety_doc)]
//!
//! The value grammar and every refusal follow `Frame.nativeStoreSection` in
//! `hosts/wasm/js/wire.mjs`. This decoder never reports its own error text: a
//! host that gets [`Status::Error`] reads that section with the JS reader, so
//! what is thrown stays the reader's own.
//!
//! JSON cannot carry `undefined`, `NaN` or the infinities. Each is written as
//! `null` and listed in the section's patch text, `[[code, ...path], ...]`, with
//! [`PATCH_UNDEFINED`]..[`PATCH_NEG_INFINITY`] codes. Negative zero is written
//! as `-0`, which `JSON.parse` keeps; other numbers use Rust's shortest
//! round-trip `{:e}` form, which `JSON.parse` reads back to the same double.
//! Text is the section's validated UTF-8, passed through (one leading byte order
//! mark dropped per string, as `TextDecoder` does).
//!
//! Revision 1 (UTF-8 text, what `store_frame_wire` writes) and revision 2 (its
//! keyed patches, `store_frame_wire::delta`) are decoded. The legacy UTF-16
//! revision 0 comes back as [`Status::Error`], so the JS reader reads it.
//!
//! A revision-2 section patches the section this session last decoded, so a
//! session must see every frame of one stream, in order. It holds each kind as a
//! tree whose nodes keep their JSON text, applies each patch to it in place and
//! writes the JSON of the whole section, the same text a revision-1 section would
//! have given, re-formatting only what the patch changed. A patch against a
//! version it does not hold comes back as [`Status::Error`] and the kind then
//! needs a whole section: the host asks for a snapshot.

use std::collections::HashSet;
use std::io::Write;

mod delta;

/// `store_frame_wire::Section::SocketHealth`..`ManagedOrders`.
pub const FIRST_KIND: u16 = 26;
pub const LAST_KIND: u16 = 33;
/// `Section::ActiveGrids`, apart from the others because 34..=38 were taken.
pub const ACTIVE_GRIDS: u16 = 39;

/// Every kind this decodes, in order.
pub fn kinds() -> impl Iterator<Item = u16> {
    (FIRST_KIND..=LAST_KIND).chain([ACTIVE_GRIDS])
}

fn slot(kind: u16) -> Option<usize> {
    kinds().position(|known| known == kind)
}
const MAX_DEPTH: u32 = 128;
/// Linear duplicate-key scans stay cheap up to this many keys.
const LINEAR_KEY_SCAN: usize = 32;

pub const PATCH_UNDEFINED: u8 = 0;
pub const PATCH_NAN: u8 = 1;
pub const PATCH_INFINITY: u8 = 2;
pub const PATCH_NEG_INFINITY: u8 = 3;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Decoded: the JSON and patch text are in the arena.
    Decoded = 2,
    /// Not decodable here: the host must read this section with the JS reader.
    Error = 3,
}

/// One present native-store section. Offsets index [`Session::arena`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SectionResult {
    pub kind: u16,
    pub status: u8,
    pub reserved: u8,
    pub json_offset: u32,
    pub json_len: u32,
    pub patch_offset: u32,
    pub patch_len: u32,
}

/// The frame header or section table cannot be walked. This is not a frame
/// validator: hosts decode only frames `new Frame()` accepted, which stays the
/// authority on STRINGS and on other sections' revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameError;

#[derive(Clone, Copy)]
struct Span {
    kind: u16,
    revision: u16,
    offset: usize,
    length: usize,
}

/// Reusable output buffers and the sections revision-2 patches apply to. Not
/// thread-safe; its owner serializes calls.
#[derive(Default)]
pub struct Session {
    results: Vec<SectionResult>,
    arena: Vec<u8>,
    scratch: Scratch,
    held: [Option<delta::Held>; (LAST_KIND - FIRST_KIND + 2) as usize],
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every native-store section `frame` carries, in kind order.
    pub fn decode(&mut self, frame: &[u8]) -> Result<&[SectionResult], FrameError> {
        self.results.clear();
        self.arena.clear();
        let sections = sections(frame)?;
        for kind in kinds() {
            let mut found = sections.iter().filter(|section| section.kind == kind);
            let Some(section) = found.next().copied() else {
                continue;
            };
            let result = if found.next().is_some() {
                SectionResult {
                    kind,
                    status: Status::Error as u8,
                    ..SectionResult::default()
                }
            } else {
                self.section(frame, section)
            };
            self.results.push(result);
        }
        Ok(&self.results)
    }

    pub fn results(&self) -> &[SectionResult] {
        &self.results
    }

    pub fn arena(&self) -> &[u8] {
        &self.arena
    }

    /// The revision-1 payload a kind's revision-2 patches now apply to.
    pub fn held(&self, kind: u16) -> Option<Vec<u8>> {
        self.held[slot(kind)?].as_ref().map(delta::Held::payload)
    }

    /// Forgets every held section, as a client does on a snapshot.
    pub fn reset(&mut self) {
        self.held = Default::default();
    }

    fn section(&mut self, frame: &[u8], section: Span) -> SectionResult {
        let error = SectionResult {
            kind: section.kind,
            status: Status::Error as u8,
            ..SectionResult::default()
        };
        let json_offset = self.arena.len();
        let slot = slot(section.kind).expect("only known kinds are decoded");
        let decoded = if section.revision == delta::REVISION {
            delta::apply(frame, section, self.held[slot].take()).map(|mut held| {
                held.write_json(&mut self.arena);
                self.scratch.patches.clear();
                held.patches(&mut self.scratch.patches);
                self.held[slot] = Some(held);
            })
        } else {
            self.held[slot] = None;
            decode_section(frame, section, &mut self.arena, &mut self.scratch)
        };
        if decoded.is_err() {
            self.arena.truncate(json_offset);
            return error;
        }
        let json_end = self.arena.len();
        if !self.scratch.patches.is_empty() {
            self.arena.push(b'[');
            self.arena.extend_from_slice(&self.scratch.patches[1..]);
            self.arena.push(b']');
        }
        let (Ok(json_offset32), Ok(json_len), Ok(patch_offset), Ok(patch_len)) = (
            u32::try_from(json_offset),
            u32::try_from(json_end - json_offset),
            u32::try_from(json_end),
            u32::try_from(self.arena.len() - json_end),
        ) else {
            self.arena.truncate(json_offset);
            return error;
        };
        SectionResult {
            kind: section.kind,
            status: Status::Decoded as u8,
            reserved: 0,
            json_offset: json_offset32,
            json_len,
            patch_offset,
            patch_len,
        }
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The section table: its layout, and the revisions of the sections decoded here.
fn sections(frame: &[u8]) -> Result<Vec<Span>, FrameError> {
    if frame.len() < 16 || &frame[..4] != b"SCXF" || u16_at(frame, 4) != 1 {
        return Err(FrameError);
    }
    let mut out = Vec::new();
    let mut offset = 16usize;
    for _ in 0..u16_at(frame, 6) {
        if offset.checked_add(8).is_none_or(|end| end > frame.len()) {
            return Err(FrameError);
        }
        let kind = u16_at(frame, offset);
        let revision = u16_at(frame, offset + 2);
        let length = u32_at(frame, offset + 4) as usize;
        let payload = offset + 8;
        if payload
            .checked_add(length)
            .is_none_or(|end| end > frame.len())
        {
            return Err(FrameError);
        }
        if slot(kind).is_some() && revision > delta::REVISION {
            return Err(FrameError);
        }
        out.push(Span {
            kind,
            revision,
            offset: payload,
            length,
        });
        offset = payload + length;
    }
    if offset != frame.len() {
        return Err(FrameError);
    }
    Ok(out)
}

#[derive(Debug)]
pub(crate) struct Refused;

#[derive(Clone, Copy)]
enum Step {
    Index(u32),
    Key { start: u32, len: u32 },
}

#[derive(Default)]
struct Scratch {
    /// UTF-8 bytes of the keys of every object being read, innermost last.
    keys: Vec<u8>,
    path: Vec<Step>,
    /// `,[code,...path]` per special value; the leading comma is dropped.
    patches: Vec<u8>,
}

fn decode_section(
    frame: &[u8],
    section: Span,
    out: &mut Vec<u8>,
    scratch: &mut Scratch,
) -> Result<(), Refused> {
    scratch.keys.clear();
    scratch.path.clear();
    scratch.patches.clear();
    let limit = section.offset + section.length;
    if section.length < 4 || section.revision != 1 {
        return Err(Refused);
    }
    // Alignment is of absolute offsets, as in the JS reader.
    // Checked: on 32-bit targets (the wasm build) the declared size can overflow.
    let Some(end) = (section.offset + 4).checked_add(u32_at(frame, section.offset) as usize) else {
        return Err(Refused);
    };
    if end > limit || end.div_ceil(8) * 8 != limit {
        return Err(Refused);
    }
    let mut reader = Reader {
        bytes: frame,
        at: section.offset + 4,
        end,
        out,
        scratch,
    };
    reader.value(0)?;
    if reader.at != end || frame[end..limit].iter().any(|&byte| byte != 0) {
        return Err(Refused);
    }
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    end: usize,
    out: &'a mut Vec<u8>,
    scratch: &'a mut Scratch,
}

impl Reader<'_> {
    fn take(&mut self, n: u64) -> Result<usize, Refused> {
        if n > (self.end - self.at) as u64 {
            return Err(Refused);
        }
        let at = self.at;
        self.at += n as usize;
        Ok(at)
    }

    fn count(&mut self) -> Result<u32, Refused> {
        let at = self.take(4)?;
        Ok(u32_at(self.bytes, at))
    }

    /// One text as the JS reader's fatal UTF-8 `TextDecoder` reads it: the byte
    /// range, inside `bytes`, that `JSON.parse` must see. Rust's UTF-8 validity
    /// rules are the WHATWG decoder's.
    fn text(&mut self) -> Result<(usize, usize), Refused> {
        let n = u64::from(self.count()?);
        let start = self.take(n)?;
        Ok((start + text_skip(&self.bytes[start..self.at])?, self.at))
    }

    fn patch(&mut self, code: u8) {
        let patches = &mut self.scratch.patches;
        patches.extend_from_slice(b",[");
        patches.push(b'0' + code);
        for step in &self.scratch.path {
            patches.push(b',');
            match *step {
                Step::Index(index) => patches.extend_from_slice(index.to_string().as_bytes()),
                Step::Key { start, len } => json_string(
                    patches,
                    &self.scratch.keys[start as usize..(start + len) as usize],
                ),
            }
        }
        patches.push(b']');
    }

    fn value(&mut self, depth: u32) -> Result<(), Refused> {
        if depth > MAX_DEPTH {
            return Err(Refused);
        }
        let tag = self.bytes[self.take(1)?];
        match tag {
            0 => {
                self.out.extend_from_slice(b"null");
                self.patch(PATCH_UNDEFINED);
            }
            1 => self.out.extend_from_slice(b"null"),
            2 => self.out.extend_from_slice(b"false"),
            3 => self.out.extend_from_slice(b"true"),
            4 => {
                let at = self.take(8)?;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&self.bytes[at..at + 8]);
                self.number(f64::from_le_bytes(raw));
            }
            5 => {
                let (start, end) = self.text()?;
                json_string(self.out, &self.bytes[start..end]);
            }
            6 => {
                let n = self.count()?;
                if u64::from(n) > (self.end - self.at) as u64 {
                    return Err(Refused);
                }
                self.out.push(b'[');
                for index in 0..n {
                    if index > 0 {
                        self.out.push(b',');
                    }
                    self.scratch.path.push(Step::Index(index));
                    self.value(depth + 1)?;
                    self.scratch.path.pop();
                }
                self.out.push(b']');
            }
            7 => {
                let n = self.count()?;
                if u64::from(n) * 5 > (self.end - self.at) as u64 {
                    return Err(Refused);
                }
                self.object(n, depth)?;
            }
            _ => return Err(Refused),
        }
        Ok(())
    }

    fn object(&mut self, n: u32, depth: u32) -> Result<(), Refused> {
        let base = self.scratch.keys.len();
        let mut spans: Vec<(u32, u32)> = Vec::with_capacity(n as usize);
        let mut seen: Option<HashSet<Vec<u8>>> = None;
        self.out.push(b'{');
        for index in 0..n {
            let start = self.scratch.keys.len();
            let (from, to) = self.text()?;
            self.scratch.keys.extend_from_slice(&self.bytes[from..to]);
            let (Ok(start32), Ok(len32)) = (
                u32::try_from(start),
                u32::try_from(self.scratch.keys.len() - start),
            ) else {
                return Err(Refused);
            };
            let keys = &self.scratch.keys;
            let key = &keys[start..];
            let duplicate = match &mut seen {
                Some(seen) => !seen.insert(key.to_vec()),
                None => {
                    let duplicate = spans
                        .iter()
                        .any(|&(s, l)| &keys[s as usize..(s + l) as usize] == key);
                    if spans.len() + 1 > LINEAR_KEY_SCAN {
                        let mut set: HashSet<Vec<u8>> = spans
                            .iter()
                            .map(|&(s, l)| keys[s as usize..(s + l) as usize].to_vec())
                            .collect();
                        set.insert(key.to_vec());
                        seen = Some(set);
                    }
                    duplicate
                }
            };
            if duplicate {
                return Err(Refused);
            }
            spans.push((start32, len32));
            if index > 0 {
                self.out.push(b',');
            }
            json_string(self.out, &self.scratch.keys[start..]);
            self.out.push(b':');
            self.scratch.path.push(Step::Key {
                start: start32,
                len: len32,
            });
            self.value(depth + 1)?;
            self.scratch.path.pop();
        }
        self.out.push(b'}');
        self.scratch.keys.truncate(base);
        Ok(())
    }

    fn number(&mut self, value: f64) {
        if let Some(code) = number_json(self.out, value) {
            self.patch(code);
        }
    }
}

/// How many leading bytes of a text the JS reader's fatal UTF-8 `TextDecoder`
/// drops: one byte order mark. Rust's UTF-8 validity rules are the WHATWG decoder's.
fn text_skip(bytes: &[u8]) -> Result<usize, Refused> {
    if bytes.is_ascii() {
        return Ok(0);
    }
    std::str::from_utf8(bytes).map_err(|_| Refused)?;
    Ok(if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else {
        0
    })
}

/// Writes a number's JSON; the patch code when it is written as `null`.
fn number_json(out: &mut Vec<u8>, value: f64) -> Option<u8> {
    if value.is_nan() {
        out.extend_from_slice(b"null");
        Some(PATCH_NAN)
    } else if value.is_infinite() {
        out.extend_from_slice(b"null");
        Some(if value > 0.0 {
            PATCH_INFINITY
        } else {
            PATCH_NEG_INFINITY
        })
    } else {
        if value == 0.0 {
            out.extend_from_slice(if value.is_sign_negative() {
                b"-0"
            } else {
                b"0"
            });
        } else if !short_decimal(out, value) {
            // Shortest round-trip digits; JSON.parse reads them back exactly.
            write!(out, "{value:e}").expect("writing to a Vec");
        }
        None
    }
}

/// `n`'s decimal digits, written at the end of `text`.
fn decimal(text: &mut [u8; 20], mut n: u64) -> &[u8] {
    let mut start = text.len();
    loop {
        start -= 1;
        text[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return &text[start..];
        }
    }
}

/// Writes `{:e}` of a non-zero finite value with at most 15 decimal places and
/// under 2^51 as that decimal's integer, the usual price or size; false otherwise.
/// Below 2^51 a value's round-trip interval holds at most one decimal per place
/// count and `value * 10^k` rounds to it, so the first `k` whose decimal reads
/// back as `value` gives the shortest digits, as `{:e}` does.
fn short_decimal(out: &mut Vec<u8>, value: f64) -> bool {
    const LIMIT: f64 = (1u64 << 51) as f64;
    let magnitude = value.abs();
    let mut scale = 1.0;
    for places in 0..=15i32 {
        let scaled = (magnitude * scale).round();
        if scaled >= LIMIT {
            return false;
        }
        if scaled / scale == magnitude {
            let mut digits = scaled as u64;
            let mut exponent = -places;
            while digits.is_multiple_of(10) {
                digits /= 10;
                exponent += 1;
            }
            let mut text = [0u8; 20];
            let text = decimal(&mut text, digits);
            if value < 0.0 {
                out.push(b'-');
            }
            out.push(text[0]);
            if text.len() > 1 {
                out.push(b'.');
                out.extend_from_slice(&text[1..]);
            }
            out.push(b'e');
            let exponent = exponent + text.len() as i32 - 1;
            if exponent < 0 {
                out.push(b'-');
            }
            let mut text = [0u8; 20];
            out.extend_from_slice(decimal(&mut text, u64::from(exponent.unsigned_abs())));
            return true;
        }
        scale *= 10.0;
    }
    false
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// A JSON string of validated UTF-8, escaping quotes, backslashes and control bytes.
fn json_string(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    // Most text needs no escape: copy runs of it whole.
    let mut rest = text;
    while let Some(at) = rest
        .iter()
        .position(|&byte| byte < 0x20 || byte == b'"' || byte == b'\\')
    {
        out.extend_from_slice(&rest[..at]);
        let byte = rest[at];
        rest = &rest[at + 1..];
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0..0x20 => out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[usize::from(byte >> 4)],
                HEX[usize::from(byte & 0xf)],
            ]),
            _ => unreachable!("only escaped bytes stop the scan"),
        }
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

// C ABI for app bindings (JSI) and the wasm build; include/scxf_native.h declares it.

#[unsafe(no_mangle)]
pub extern "C" fn scxf_session_new() -> *mut Session {
    Box::into_raw(Box::new(Session::new()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_free(session: *mut Session) {
    if !session.is_null() {
        drop(unsafe { Box::from_raw(session) });
    }
}

/// The number of results, or -1 when the section table cannot be walked.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_decode(
    session: *mut Session,
    frame: *const u8,
    len: usize,
) -> i32 {
    let session = unsafe { &mut *session };
    let frame = if len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(frame, len) }
    };
    match session.decode(frame) {
        // At most eight results: one per native-store kind.
        Ok(results) => results.len() as i32,
        Err(FrameError) => -1,
    }
}

/// Forgets every held section, as a client does on a snapshot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_reset(session: *mut Session) {
    unsafe { &mut *session }.reset();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_results(session: *const Session) -> *const SectionResult {
    unsafe { &*session }.results.as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_arena(session: *const Session) -> *const u8 {
    unsafe { &*session }.arena.as_ptr()
}

/// A buffer the wasm host writes a frame into.
#[unsafe(no_mangle)]
pub extern "C" fn scxf_alloc(len: usize) -> *mut u8 {
    let mut buffer = std::mem::ManuallyDrop::new(Vec::<u8>::with_capacity(len));
    buffer.as_mut_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_dealloc(buffer: *mut u8, len: usize) {
    if !buffer.is_null() {
        drop(unsafe { Vec::from_raw_parts(buffer, 0, len) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(sections: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
        let mut out = b"SCXF\x01\0".to_vec();
        out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
        out.extend_from_slice(&0f64.to_le_bytes());
        for (kind, revision, payload) in sections {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&revision.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    fn value(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        out
    }

    fn text(session: &Session, result: &SectionResult) -> (String, String) {
        let arena = session.arena();
        let json = &arena[result.json_offset as usize..][..result.json_len as usize];
        let patch = &arena[result.patch_offset as usize..][..result.patch_len as usize];
        (
            String::from_utf8(json.to_vec()).unwrap(),
            String::from_utf8(patch.to_vec()).unwrap(),
        )
    }

    #[test]
    fn specials_become_patches() {
        let mut body = vec![6, 3, 0, 0, 0, 0, 4];
        body.extend_from_slice(&f64::NAN.to_le_bytes());
        body.push(4);
        body.extend_from_slice(&(-0f64).to_le_bytes());
        let bytes = frame(&[(29, 1, value(&body))]);
        let mut session = Session::new();
        let results = session.decode(&bytes).unwrap().to_vec();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Decoded as u8);
        assert_eq!(
            text(&session, &results[0]),
            ("[null,null,-0]".into(), "[[0,0],[1,1]]".into())
        );
    }

    #[test]
    fn utf8_text_passes_through_without_one_byte_order_mark() {
        let mut body = vec![5, 9, 0, 0, 0, 0xef, 0xbb, 0xbf];
        body.extend_from_slice("caf\u{e9}\"".as_bytes());
        let mut session = Session::new();
        let results = session
            .decode(&frame(&[(27, 1, value(&body))]))
            .unwrap()
            .to_vec();
        assert_eq!(text(&session, &results[0]).0, "\"caf\u{e9}\\\"\"");
    }

    #[test]
    fn numbers_read_back_exactly() {
        let mut session = Session::new();
        for (number, written) in [
            (1.5e21, "1.5e21"),
            (5e-324, "5e-324"),
            (3.0, "3e0"),
            (-0.25, "-2.5e-1"),
        ] {
            let mut body = vec![4];
            body.extend_from_slice(&f64::to_le_bytes(number));
            let results = session
                .decode(&frame(&[(31, 1, value(&body))]))
                .unwrap()
                .to_vec();
            let (json, _) = text(&session, &results[0]);
            assert_eq!(json, written);
            assert_eq!(json.parse::<f64>().unwrap().to_bits(), number.to_bits());
        }
    }

    #[test]
    fn short_decimals_write_what_the_formatter_writes() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut values = vec![
            0.1 + 0.2,
            1e15,
            2f64.powi(51),
            2f64.powi(51) - 1.0,
            123456.789e-10,
        ];
        for _ in 0..200_000 {
            let places = (next() % 16) as i32;
            let digits = (next() % (1 << 52)) >> (next() % 52);
            values.push(digits as f64 / 10f64.powi(places));
            values.push(f64::from_bits(next() >> 2));
        }
        let mut fast_paths = 0;
        for value in values.into_iter().flat_map(|value| [value, -value]) {
            if value == 0.0 || !value.is_finite() {
                continue;
            }
            let mut fast = Vec::new();
            if short_decimal(&mut fast, value) {
                fast_paths += 1;
                assert_eq!(
                    String::from_utf8(fast).unwrap(),
                    format!("{value:e}"),
                    "{value:?}"
                );
            }
        }
        assert!(
            fast_paths > 300_000,
            "{fast_paths} values took the fast path"
        );
    }

    #[test]
    fn legacy_revision_zero_is_left_to_the_js_reader() {
        let mut session = Session::new();
        let payload = value(&[5, 1, 0, 0, 0, b'a', 0]);
        assert_eq!(
            session.decode(&frame(&[(26, 0, payload)])).unwrap()[0].status,
            Status::Error as u8,
        );
    }

    #[test]
    fn duplicate_sections_and_keys_refuse() {
        let mut session = Session::new();
        let one = value(&[1]);
        let results = session
            .decode(&frame(&[(31, 1, one.clone()), (31, 1, one)]))
            .unwrap();
        assert_eq!(results[0].status, Status::Error as u8);
        let body = [7, 2, 0, 0, 0, 1, 0, 0, 0, b'a', 1, 1, 0, 0, 0, b'a', 1];
        let results = session.decode(&frame(&[(32, 1, value(&body))])).unwrap();
        assert_eq!(results[0].status, Status::Error as u8);
    }

    fn text_value(text: &str) -> Vec<u8> {
        let mut out = vec![5];
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        out
    }

    fn number(value: f64) -> Vec<u8> {
        let mut out = vec![4];
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    fn record(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = vec![7];
        out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        for (key, value) in fields {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(value);
        }
        out
    }

    fn array(items: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![6];
        out.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    fn row(id: &str, value: f64) -> Vec<u8> {
        record(&[("id", text_value(id)), ("v", number(value))])
    }

    /// A revision-2 payload: `base`, `version`, then the value or patch.
    fn revision2(base: u32, version: u32, body: &[u8]) -> Vec<u8> {
        let mut inner = base.to_le_bytes().to_vec();
        inner.extend_from_slice(&version.to_le_bytes());
        inner.extend_from_slice(body);
        value(&inner)
    }

    /// Decodes one section of `kind`; its JSON and patch text, or None when refused.
    fn decode_one(
        session: &mut Session,
        revision: u16,
        payload: Vec<u8>,
    ) -> Option<(String, String)> {
        let results = session
            .decode(&frame(&[(28, revision, payload)]))
            .unwrap()
            .to_vec();
        (results[0].status == Status::Decoded as u8).then(|| text(session, &results[0]))
    }

    #[test]
    fn patches_apply_in_place_as_the_whole_section_reads() {
        let mut session = Session::new();
        let whole = array(&[row("a", f64::NAN), row("b", 1.0), row("c", 2.0)]);
        decode_one(&mut session, 2, revision2(0, 1, &whole)).unwrap();
        // Replace b's v, delete c, add d, then order d, b, a.
        let mut patch = vec![8, 1, 2, 1 << 1, 8, 0, 1, 1 << 1];
        patch.extend_from_slice(&number(5.0));
        patch.extend_from_slice(&[0, 0, 1]);
        patch.extend_from_slice(&row("d", f64::INFINITY));
        patch.extend_from_slice(&[1, 2, 4, 1 << 1 | 1, 1 << 1, 0]);
        let patched = decode_one(&mut session, 2, revision2(1, 2, &patch)).unwrap();
        let expected = array(&[row("d", f64::INFINITY), row("b", 5.0), row("a", f64::NAN)]);
        let mut whole_session = Session::new();
        let expected = decode_one(&mut whole_session, 1, value(&expected)).unwrap();
        assert_eq!(patched, expected);
        assert_eq!(patched.1, r#"[[2,0,"v"],[1,2,"v"]]"#);
    }

    #[test]
    fn a_repeated_or_changed_row_id_refuses_and_forgets_the_kind() {
        let whole = array(&[row("a", 1.0), row("b", 2.0)]);
        // Adds a second row "a".
        let mut repeated = vec![8, 1, 1, 1];
        repeated.extend_from_slice(&row("a", 3.0));
        repeated.extend_from_slice(&[0, 0]);
        // Replaces row 0 with a row whose id is "z".
        let mut renamed = vec![8, 1, 1, 0];
        renamed.extend_from_slice(&row("z", 3.0));
        renamed.extend_from_slice(&[0, 0]);
        for patch in [repeated, renamed] {
            let mut session = Session::new();
            decode_one(&mut session, 2, revision2(0, 1, &whole)).unwrap();
            assert!(decode_one(&mut session, 2, revision2(1, 2, &patch)).is_none());
            assert!(session.held(28).is_none());
            // The next patch has nothing to apply to.
            assert!(decode_one(&mut session, 2, revision2(2, 3, &[8, 1, 0, 0, 0])).is_none());
        }
    }

    #[test]
    fn an_index_patch_that_repeats_a_row_id_makes_the_next_addition_refuse() {
        let mut session = Session::new();
        let whole = array(&[row("a", 1.0), row("b", 2.0)]);
        decode_one(&mut session, 2, revision2(0, 1, &whole)).unwrap();
        // Add c: the rows are now known distinct.
        let mut add_c = vec![8, 1, 1, 1];
        add_c.extend_from_slice(&row("c", 3.0));
        add_c.extend_from_slice(&[0, 0]);
        decode_one(&mut session, 2, revision2(1, 2, &add_c)).unwrap();
        // By index, row 1 becomes a second "a".
        let mut index = vec![8, 2, 1, 1 << 1];
        index.extend_from_slice(&row("a", 4.0));
        index.extend_from_slice(&[0, 0]);
        decode_one(&mut session, 2, revision2(2, 3, &index)).unwrap();
        // Adding d now meets two rows with one id, which the reader refuses.
        let mut add_d = vec![8, 1, 1, 1];
        add_d.extend_from_slice(&row("d", 5.0));
        add_d.extend_from_slice(&[0, 0]);
        assert!(decode_one(&mut session, 2, revision2(3, 4, &add_d)).is_none());
    }

    #[test]
    fn an_added_key_whose_text_repeats_refuses() {
        let mut session = Session::new();
        let whole = record(&[("x", number(1.0))]);
        decode_one(&mut session, 2, revision2(0, 1, &whole)).unwrap();
        // "\u{feff}x" reads as "x", which the reader refuses as a repeated key.
        let key = "\u{feff}x".as_bytes();
        let mut patch = vec![8, 0, 1, (key.len() << 1 | 1) as u8];
        patch.extend_from_slice(key);
        patch.extend_from_slice(&number(2.0));
        patch.extend_from_slice(&[0, 0]);
        assert!(decode_one(&mut session, 2, revision2(1, 2, &patch)).is_none());
    }

    #[test]
    fn bad_frames_refuse() {
        let mut session = Session::new();
        assert_eq!(session.decode(b"SCXF"), Err(FrameError));
        let mut bytes = frame(&[(26, 1, value(&[1]))]);
        bytes.push(0);
        assert_eq!(session.decode(&bytes), Err(FrameError));
    }
}
