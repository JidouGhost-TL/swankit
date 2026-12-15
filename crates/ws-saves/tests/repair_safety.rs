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
