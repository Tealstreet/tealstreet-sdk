//! The app-side decoder (hosts/scxf-native) reads what store_frame_wire writes, and
//! its section range is the encoder's.
use safe_cex_engine::store_frame_wire::{Section, append, empty, encode};
use safe_cex_scxf_native::{ACTIVE_GRIDS, FIRST_KIND, LAST_KIND, Session, Status, kinds};

#[test]
fn the_decoder_covers_every_encoded_section() {
    assert_eq!(FIRST_KIND, Section::SocketHealth as u16);
    assert_eq!(LAST_KIND, Section::ManagedOrders as u16);
    assert_eq!(ACTIVE_GRIDS, Section::ActiveGrids as u16);
    let native = (0..=u16::from(u8::MAX)).filter(|kind| Section::is_native(*kind));
    assert!(native.eq(kinds()));
}

#[test]
fn the_decoder_reads_what_the_encoder_writes() {
    let value = serde_json::json!({
        "id": "o-1",
        "rows": [{"pnl": -0.25, "size": 3.5, "full": true, "note": null}, []],
        "text": "caf\u{e9} \u{1f680} \"q\" \\ \n",
        "big": 1e21,
        "tiny": 5e-324,
    });
    let mut frame = empty(0.0);
    append(&mut frame, Section::OrdersRisk, &encode(&value));
    let mut session = Session::new();
    let result = session.decode(&frame).unwrap()[0];
    assert_eq!(result.status, Status::Decoded as u8);
    assert_eq!(result.patch_len, 0);
    let json = &session.arena()[result.json_offset as usize..][..result.json_len as usize];
    let decoded: serde_json::Value = serde_json::from_slice(json).unwrap();
    assert_eq!(decoded, value);
}
