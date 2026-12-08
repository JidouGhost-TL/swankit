#[allow(dead_code)]
mod review;

use serde_json::json;

#[test]
fn normalize_keeps_nested_semantic_file_numbers() {
    let mut value = json!({"file":"transport", "slots":[{"file":2, "nested":{"file":3}}]});
    ws_saves::normalize(&mut value);
    assert_eq!(value, json!({"slots":[{"file":2,"nested":{"file":3}}]}));
}

#[test]
fn shift_jis_preserves_jis_wave_dash_and_minus_and_rejects_vendor_extensions() {
    assert_eq!(
        formatkit_core::text::decode_shift_jis_jis0208(&[129, 96, 129, 124]).unwrap(),
        "〜−"
    );
    assert!(formatkit_core::text::decode_shift_jis_jis0208(&[135, 64]).is_err());
}

#[test]
fn repair_failure_is_transactional_and_preserves_input_bytes() {
    let f = review::schema_format(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0x5a]}],
        "checksums": [{
            "name": "sum8_tail",
            "algorithm": {"kind": "sum8"},
            "covered_ranges": [{"start": 0, "end": 127}],
            "stored_offset": 127,
            "stored_width": 1,
            "endian": "little"
        }],
        "repair_supported": true,
        "tags": []
    }));
    let mut image = [0u8; 128];
    assert!(f.fix(&mut image, "sample.eeprom").is_err());
    assert_eq!(image, [0u8; 128]);
}

#[test]
fn recognition_does_not_decode_companion_medium_as_primary() {
    let mut definition = review::schema_definition(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0xa5]}],
        "checksums": [],
        "repair_supported": false,
        "tags": ["checksum_free"]
    }));
    definition["media"] = json!([
        {"kind":"cartridge-eeprom","sizes":[128]},
        {"kind":"internal-eeprom","sizes":[32]}
    ]);
    let format = ws_saves::Format::from_json(&definition.to_string()).unwrap();
    assert!(
        format.accepts_size(32),
        "companion remains a declared physical medium"
    );
    let mut companion = [0u8; 32];
    companion[0] = 0xa5;
    assert!(
        format
            .recognize_with_context(&companion, "console.eeprom", &Default::default())
            .unwrap()
            .is_none(),
        "companion must not enter primary semantic recognition"
    );
    let mut primary = [0u8; 128];
    primary[0] = 0xa5;
    assert!(format
        .recognize_with_context(&primary, "primary.eeprom", &Default::default())
        .unwrap()
        .is_some());
}

#[test]
fn cp932_decodes_jis_and_lossy_recovery_cleanly() {
    assert_eq!(
        formatkit_core::text::decode_cp932(&[129, 160]).unwrap(),
        "□"
    );
    assert!(formatkit_core::text::decode_cp932(&[0x81, 0x20]).is_err());
    assert!(formatkit_core::text::decode_cp932_lossy(&[0x81, 0x20]).contains('\u{fffd}'));
}
