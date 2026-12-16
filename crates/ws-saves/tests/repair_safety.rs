#[allow(dead_code)]
mod review;

use serde_json::json;
use ws_saves::Format;

fn declarative_sum8_format() -> Format {
    review::schema_format(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [7]}],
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
    }))
}

#[test]
fn declarative_decode_verify_and_repair_work_without_program() {
    let format = declarative_sum8_format();
    let mut image = [0u8; 128];
    image[0] = 7;
    assert_eq!(
        format.decode(&image, "sample.eeprom").unwrap()["valid"],
        false
    );
    assert_eq!(
        format.verify(&image, "sample.eeprom").unwrap()["/checksum_ok"],
        false
    );
    format.fix(&mut image, "sample.eeprom").unwrap();
    let mut expected = [0u8; 128];
    expected[0] = 7;
    expected[127] = 7;
    assert_eq!(image, expected);
    assert_eq!(
        format.decode(&image, "sample.eeprom").unwrap()["valid"],
        true
    );
    assert_eq!(
        format.verify(&image, "sample.eeprom").unwrap()["/checksum_ok"],
        true
    );
}

#[test]
fn repair_refuses_missing_magic_guard_transactionally() {
    let format = declarative_sum8_format();
    let mut image = [3u8; 128];
    let before = image;
    assert!(format.fix(&mut image, "sample.eeprom").is_err());
    assert_eq!(image, before);
    assert!(format
        .recognize_with_context(&image, "sample.eeprom", &Default::default())
        .unwrap()
        .is_none());
}

#[test]
fn repair_unsupported_definition_refuses_fix_transactionally() {
    let format = review::schema_format(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0xa5]}],
        "checksums": [],
        "repair_supported": false,
        "tags": ["checksum_free"]
    }));
    assert!(!format.repair_supported());
    let mut image = [0u8; 128];
    image[0] = 0xa5;
    let before = image;
    assert!(format
        .fix(&mut image, "sample.eeprom")
        .unwrap_err()
        .to_string()
        .contains("no repair operation"));
    assert_eq!(image, before);
}

#[test]
fn blank_image_cannot_be_repaired_into_valid_save() {
    let format = review::schema_format(json!({
        "outer_guards": [],
        "checksums": [{
            "name": "xor8_tail",
            "algorithm": {"kind": "xor8"},
            "covered_ranges": [{"start": 0, "end": 127}],
            "stored_offset": 127,
            "stored_width": 1,
            "endian": "little",
            "seed": 33
        }],
        "repair_supported": true,
        "validator_hook": "ws_non_blank",
        "tags": []
    }));
    for fill in [0x00u8, 0xffu8] {
        let mut blank = [fill; 128];
        let before = blank;
        assert!(format.fix(&mut blank, "blank.eeprom").is_err());
        assert_eq!(blank, before);
        assert!(format
            .recognize_with_context(&blank, "blank.eeprom", &Default::default())
            .unwrap()
            .is_none());
    }
}

#[test]
fn multi_checksum_verify_exposes_each_check_flag() {
    let format = review::schema_format(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0x42]}],
        "checksums": [
            {
                "name": "hdr_sum8",
                "algorithm": {"kind": "sum8"},
                "covered_ranges": [{"start": 0, "end": 15}],
                "stored_offset": 15,
                "stored_width": 1,
                "endian": "little"
            },
            {
                "name": "body_xor8",
                "algorithm": {"kind": "xor8"},
                "covered_ranges": [{"start": 16, "end": 127}],
                "stored_offset": 127,
                "stored_width": 1,
                "endian": "little",
                "seed": 0x55
            }
        ],
        "repair_supported": true,
        "tags": []
    }));
    let mut img = [0u8; 128];
    img[0] = 0x42;
    img[20] = 0x99;
    format.fix(&mut img, "sample.eeprom").unwrap();
    let checks = format.verify(&img, "sample.eeprom").unwrap();
    assert_eq!(checks["/valid"], true);
    assert_eq!(checks["/checksum_ok"], true);
    assert_eq!(checks["/checks/hdr_sum8/ok"], true);
    assert_eq!(checks["/checks/body_xor8/ok"], true);

    img[20] ^= 0x01;
    let bad = format.verify(&img, "sample.eeprom").unwrap();
    assert_eq!(bad["/valid"], false);
    assert_eq!(bad["/checksum_ok"], false);
    assert_eq!(bad["/checks/hdr_sum8/ok"], true);
    assert_eq!(bad["/checks/body_xor8/ok"], false);
}

#[test]
fn explicit_decode_and_repair_reject_non_primary_lengths() {
    let format = declarative_sum8_format();
    for length in [64, 127, 129] {
        let mut image = vec![0; length];
        image[0] = 7;
        let original = image.clone();
        assert!(format.decode(&image, "sample.eeprom").is_err());
        assert!(format.verify(&image, "sample.eeprom").is_err());
        assert!(format.fix(&mut image, "sample.eeprom").is_err());
        assert_eq!(image, original);
        assert!(format.repair_schema(&mut image, "sample.eeprom").is_err());
        assert_eq!(image, original);
    }
}

#[test]
fn companion_fields_do_not_alias_cartridge_bytes_even_on_decode_failure() {
    let mut def = review::schema_definition(json!({
        "outer_guards":[{"kind":"magic","offset":0,"bytes":[7]}]
    }));
    def["media"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind":"internal-eeprom","sizes":[128]}));
    let mut owner = def["fields"][0].clone();
    owner["name"] = json!("owner");
    owner["medium"] = json!("internal EEPROM");
    let fields = def["fields"].as_array_mut().unwrap();
    let index = fields.len();
    fields.push(owner);
    let f = Format::from_json(&def.to_string()).unwrap();
    for marker in [0, 7] {
        let mut b = [0u8; 128];
        b[0] = marker;
        b[1] = 23;
        let decoded = f.decode(&b, "fixture").unwrap();
        assert_eq!(decoded["fields"]["setting"], 23);
        assert!(decoded["fields"].get("owner").is_none());
        assert!(!f.field_applies(index, b.len()));
        for skip in [true, false] {
            assert!(f
                .set_field_with_options(&mut b, index, &json!(42), skip)
                .is_err());
            assert_eq!(b[1], 23);
        }
    }
}

#[test]
fn diagnostic_decode_keeps_both_fields_when_paths_collide() {
    let mut def = review::schema_definition(json!({
        "outer_guards":[{"kind":"magic","offset":0,"bytes":[7]}]
    }));
    def["fields"][0]["name"] = json!("slot.day");
    let mut second = def["fields"][0].clone();
    second["offset"] = json!(2);
    def["fields"].as_array_mut().unwrap().push(second);
    let format = Format::from_json(&def.to_string()).unwrap();
    for marker in [0, 7] {
        let mut b = [0; 128];
        b[..3].copy_from_slice(&[marker, 8, 12]);
        let value = format.decode(&b, "fixture").unwrap();
        assert_eq!(value["fields"]["slot_day#0"], 8);
        assert_eq!(value["fields"]["slot_day#1"], 12);
    }
}

#[test]
fn save_context_requires_supported_schema_and_byte_values() {
    use ws_saves::DecodeContext;
    let ctx = DecodeContext::from_json(
        br#"{"schema":"swankit-save-context/1","tables":{"key":[1,2]},"images":{"copy":[3]}}"#,
    )
    .unwrap();
    assert_eq!(ctx.tables["key"], [1, 2]);
    assert_eq!(ctx.images["copy"], [3]);
    for invalid in [
        r#"{"schema":"unknown"}"#,
        r#"{"schema":"swankit-save-context/1","tables":{"key":[256]}}"#,
        r#"{"schema":"swankit-save-context/1","other":[]}"#,
    ] {
        assert!(DecodeContext::from_json(invalid.as_bytes()).is_err());
    }
}
