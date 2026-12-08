#[allow(dead_code)]
mod review;

use serde_json::json;
use ws_saves::Format;

fn magic_and_checksum_format(exclude: &[&str]) -> Format {
    let mut def = review::schema_definition(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0x43, 0x4b, 0x34, 0x32]}],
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
    def["validity"]["exclude"] = json!(exclude);
    Format::from_json(&def.to_string()).unwrap()
}

#[test]
fn valid_magic_and_checksum_establishes_positive_recognition_evidence() {
    let fmt = magic_and_checksum_format(&[]);
    let mut img = [0u8; 128];
    img[0..4].copy_from_slice(b"CK42");
    img[4] = 0x11;
    fmt.fix(&mut img, "sample.eeprom").unwrap();

    let ev = fmt
        .recognize_with_context(&img, "sample.eeprom", &Default::default())
        .unwrap()
        .expect("valid save must be recognized");
    assert_eq!(ev.usable_flags, 1);
    assert!(ev.checks_passed >= 2);
    assert_eq!(ev.checks_failed, 0);
}

#[test]
fn invalid_magic_or_corrupt_checksum_refuses_recognition() {
    let fmt = magic_and_checksum_format(&[]);
    let mut img = [0u8; 128];
    img[0..4].copy_from_slice(b"CK42");
    fmt.fix(&mut img, "sample.eeprom").unwrap();

    // Corrupt checksum byte -> outer_guards_ok is true, but valid is false -> refused!
    let mut bad_csum = img;
    bad_csum[127] ^= 0x01;
    assert!(fmt
        .recognize_with_context(&bad_csum, "sample.eeprom", &Default::default())
        .unwrap()
        .is_none());

    // Corrupt magic byte and re-sign checksum manually -> checksum_ok is true, but valid is false -> refused!
    let mut bad_magic = img;
    bad_magic[0] = b'X';
    let sum: u8 = bad_magic[..127]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    bad_magic[127] = sum;
    assert_eq!(
        fmt.decode(&bad_magic, "sample.eeprom").unwrap()["valid"],
        false
    );
    assert!(fmt
        .recognize_with_context(&bad_magic, "sample.eeprom", &Default::default())
        .unwrap()
        .is_none());
}

#[test]
fn validity_exclusions_and_malformed_policy_are_enforced() {
    // Checksum-free magic-only definition: excluding "valid" removes all positive evidence.
    let mut def = review::schema_definition(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0xa5]}],
        "checksums": [],
        "repair_supported": false,
        "tags": ["checksum_free"]
    }));
    def["validity"]["exclude"] = json!(["valid"]);
    let fmt = Format::from_json(&def.to_string()).unwrap();
    let mut img = [0u8; 128];
    img[0] = 0xa5;
    assert!(fmt
        .recognize_with_context(&img, "sample.eeprom", &Default::default())
        .unwrap()
        .is_none());

    // Unsupported validity policy returns Err.
    def["validity"]["policy"] = json!("unknown");
    let bad_policy = Format::from_json(&def.to_string()).unwrap();
    assert!(bad_policy
        .recognize_with_context(&img, "sample.eeprom", &Default::default())
        .is_err());

    // Empty exclusion name returns Err.
    def["validity"]["policy"] = json!("schema");
    def["validity"]["exclude"] = json!([""]);
    let empty_excl = Format::from_json(&def.to_string()).unwrap();
    assert!(empty_excl
        .recognize_with_context(&img, "sample.eeprom", &Default::default())
        .is_err());
}

#[test]
fn blank_zero_and_ff_images_are_rejected_under_ws_non_blank() {
    let fmt = review::schema_format(json!({
        "outer_guards": [],
        "checksums": [{
            "name": "sum8_tail",
            "algorithm": {"kind": "sum8"},
            "covered_ranges": [{"start": 0, "end": 127}],
            "stored_offset": 127,
            "stored_width": 1,
            "endian": "little"
        }],
        "repair_supported": true,
        "validator_hook": "ws_non_blank",
        "tags": []
    }));
    for fill in [0x00u8, 0xffu8] {
        let blank = [fill; 128];
        assert!(fmt
            .recognize_with_context(&blank, "blank.eeprom", &Default::default())
            .unwrap()
            .is_none());
    }
    let mut active = [0u8; 128];
    active[1] = 42;
    fmt.fix(&mut active, "active.eeprom").unwrap();
    assert!(fmt
        .recognize_with_context(&active, "active.eeprom", &Default::default())
        .unwrap()
        .is_some());
}
