#[allow(dead_code)]
mod review;

use formatkit_schema::{FieldEdit, Value as SchemaValue};
use serde_json::json;
use ws_saves::{schema_bridge::schema_value_to_json, DecodeContext, Format};

#[test]
fn oversized_image_and_context_tables_return_errors_without_panicking() {
    let fmt = review::schema_format(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0xa5]}],
        "checksums": [],
        "repair_supported": false,
        "tags": ["checksum_free"]
    }));
    let huge = vec![0u8; 1_048_577];
    assert!(fmt.decode(&huge, "huge.eeprom").is_err());

    let mut ctx = DecodeContext::default();
    ctx.tables.insert("T".into(), huge);
    assert!(fmt
        .decode_with_context(&[0xa5; 128], "ok.eeprom", &ctx)
        .is_err());
    let mut img = [0xa5; 128];
    assert!(fmt.fix_with_context(&mut img, "ok.eeprom", &ctx).is_err());
    assert_eq!(img, [0xa5; 128]);
}

#[test]
fn malformed_schema_rules_and_bounds_return_errors_without_panicking() {
    // Unknown checksum algorithm in schema_rules
    let mut def = review::schema_definition(json!({
        "outer_guards": [],
        "checksums": [{
            "name": "bad_csum",
            "algorithm": {"kind": "unknown_algo_xyz"},
            "covered_ranges": [{"start": 0, "end": 127}],
            "stored_offset": 127,
            "stored_width": 1,
            "endian": "little"
        }],
        "repair_supported": true,
        "tags": []
    }));
    let fmt = Format::from_json(&def.to_string()).unwrap();
    let result = std::panic::catch_unwind(|| fmt.decode(&[0u8; 128], "sample.eeprom"));
    assert!(result.is_ok(), "malformed schema_rules must not panic");
    // Out-of-bounds field offset rejected at load time
    def["fields"][0]["offset"] = json!(2_000_000);
    assert!(Format::from_json(&def.to_string()).is_err());
}

#[test]
fn conflicting_edits_and_constraint_violations_do_not_mutate_bytes() {
    let mut def = review::schema_definition(json!({
        "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [0xa5]}],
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
    def["fields"][0]["constraint"] = json!({"kind": "unsigned-range", "minimum": 0, "maximum": 9});
    let fmt = Format::from_json(&def.to_string()).unwrap();

    let mut img = [0u8; 128];
    img[0] = 0xa5;
    fmt.fix(&mut img, "sample.eeprom").unwrap();
    let before = img;

    // Out-of-range edit via set_field fails without mutating bytes.
    assert!(fmt.set_field(&mut img, 0, &json!(10)).is_err());
    assert_eq!(img, before);

    // Out-of-range edit via patch_schema fails cleanly.
    assert!(fmt
        .patch_schema(&img, &[FieldEdit::new("setting", SchemaValue::UInt(10))])
        .is_err());

    // Valid edit via patch_schema updates field and re-signs checksum.
    let patched = fmt
        .patch_schema(&img, &[FieldEdit::new("setting", SchemaValue::UInt(7))])
        .unwrap();
    assert_eq!(patched[1], 7);
    assert_eq!(
        fmt.decode(&patched, "sample.eeprom").unwrap()["valid"],
        true
    );
}

#[test]
fn schema_value_to_json_converts_all_variants_cleanly() {
    let mut map = std::collections::BTreeMap::new();
    map.insert("u".into(), SchemaValue::UInt(42));
    map.insert("i".into(), SchemaValue::Int(-7));
    map.insert("b".into(), SchemaValue::Bool(true));
    map.insert("s".into(), SchemaValue::String("ok".into()));
    map.insert("raw".into(), SchemaValue::Bytes(vec![1, 2, 3]));
    map.insert("arr".into(), SchemaValue::Array(vec![SchemaValue::Null]));
    let out = schema_value_to_json(&SchemaValue::Object(map));
    assert_eq!(
        out,
        json!({
            "u": 42,
            "i": -7,
            "b": true,
            "s": "ok",
            "raw": [1, 2, 3],
            "arr": [null]
        })
    );
}
