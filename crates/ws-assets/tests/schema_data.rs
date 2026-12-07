//! End-to-end integration tests for `ws.data.schema` (`formatkit.schema/1`)
//! through `formatkit.asset-map.v1` loading, `verify`, `extract`, `replace`,
//! framing (`header_bytes` / `trailer_bytes`), and negative error cases.
use serde_json::{json, Value};
use ws_assets::{
    extract, fix_checksum, replace, sha256_hex, to_formatkit_v1, verify, Charmaps, ExtractedFile,
    FormatkitMappingKind, LoadedAssetMap, ReplaceInput, Replacement, FORMATKIT_SCHEMA,
    FORMATKIT_SCHEMA_VERSION,
};

fn build_synthetic_rom() -> Vec<u8> {
    let mut rom = vec![0xFFu8; 65536];
    // Minimal WonderSwan footer at end of 64 KiB ROM.
    rom[65536 - 16..].fill(0);
    rom[65536 - 6] = 0x01; // 1 Mbit size code
    rom
}

fn wrap_fk_map(rom: &[u8], entries: Vec<Value>) -> Value {
    json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(rom) },
            "total_bytes": rom.len()
        },
        "entries": entries
    })
}

fn extracted_json(files: &[(String, ExtractedFile)], name: &str) -> Value {
    let (_, file) = files
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("missing extracted file {name}"));
    match file {
        ExtractedFile::Bytes(bytes) => serde_json::from_slice(bytes).expect("valid JSON"),
        ExtractedFile::Image(_) => panic!("{name} unexpectedly extracted as image"),
    }
}

#[test]
fn ws_data_schema_record_table_verify_extract_replace_and_conservation() {
    let mut rom = build_synthetic_rom();
    // 3 records x 6 bytes = 18 bytes at 0x0100:
    //   offset 0: id (u8)
    //   offset 1: pad/unclaimed byte (0xAA, 0xBB, 0xCC) -> must be conserved!
    //   offset 2: atk (u16 le)
    //   offset 4: cost (u16 le)
    let table_off = 0x0100usize;
    let raw_table: [u8; 18] = [
        1,
        0xAA,
        10,
        0,
        100,
        0, // row 0
        2,
        0xBB,
        25,
        0,
        250,
        0, // row 1
        3,
        0xCC,
        40,
        0,
        (500u16 & 0xFF) as u8,
        (500u16 >> 8) as u8, // row 2
    ];
    rom[table_off..table_off + raw_table.len()].copy_from_slice(&raw_table);
    fix_checksum(&mut rom).unwrap();

    let schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.item_table",
        "endian": "little",
        "coverage": "sparse",
        "body": {
            "kind": "record_table",
            "stride": 6,
            "count": { "kind": "fixed", "count": 3 },
            "fields": [
                { "name": "id", "offset": 0, "field_type": { "kind": "u8" }, "bounds": { "min": 1, "max": 100 } },
                { "name": "atk", "offset": 2, "field_type": { "kind": "u16" }, "bounds": { "min": 0, "max": 999 } },
                { "name": "cost", "offset": 4, "field_type": { "kind": "u16" } }
            ]
        }
    });

    let fk_json = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "items",
            "offset": table_off,
            "size": raw_table.len(),
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": {
                "kind": "exe-indexed",
                "params": { "schema": schema }
            }
        })],
    );

    let loaded = LoadedAssetMap::from_json(fk_json.to_string().as_bytes()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::default();

    // 1. Verify passes (including decode + bit-exact no-op patch).
    let report = verify(&map, &cm, &rom).unwrap();
    assert!(report.ok(), "verify errors: {:?}", report.errors);

    // 2. Round-trip back to formatkit.asset-map.v1 preserves ws.data.schema & exe-indexed.
    let fk_roundtrip = to_formatkit_v1(&map, &rom).unwrap();
    assert_eq!(fk_roundtrip.entries.len(), 1);
    let e = &fk_roundtrip.entries[0];
    assert_eq!(e.format_id.as_deref(), Some("ws.data.schema"));
    let mapping = e.mapping.as_ref().unwrap();
    assert_eq!(mapping.kind, FormatkitMappingKind::ExeIndexed);
    assert_eq!(mapping.opaque_class, None);
    assert!(mapping
        .params
        .as_ref()
        .and_then(|p| p.get("schema"))
        .is_some());

    // 3. Extract produces structured JSON + raw .bin.
    let ext = extract(&map, &cm, &rom).unwrap();
    assert_eq!(ext.failures, 0);
    let decoded = extracted_json(&ext.files, "items.json");
    assert_eq!(decoded["rows"][0]["id"], 1);
    assert_eq!(decoded["rows"][0]["atk"], 10);
    assert_eq!(decoded["rows"][2]["cost"], 500);

    // 4a. Replace via explicit edit list JSON.
    let edits_json = json!([
        { "path": "rows[0].atk", "value": 99 },
        { "path": "rows[2].cost", "value": 777 }
    ]);
    let outcome = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "items".into(),
            input: ReplaceInput::Json(edits_json),
        },
    )
    .unwrap();
    assert!(verify(&outcome.map, &cm, &outcome.rom).unwrap().ok());
    // Untouched padding bytes (0xAA, 0xBB, 0xCC) are conserved verbatim.
    assert_eq!(outcome.rom[table_off + 1], 0xAA);
    assert_eq!(outcome.rom[table_off + 7], 0xBB);
    assert_eq!(outcome.rom[table_off + 13], 0xCC);
    let ext2 = extract(&outcome.map, &cm, &outcome.rom).unwrap();
    let decoded2 = extracted_json(&ext2.files, "items.json");
    assert_eq!(decoded2["rows"][0]["atk"], 99);
    assert_eq!(decoded2["rows"][1]["atk"], 25);
    assert_eq!(decoded2["rows"][2]["cost"], 777);

    // 4b. Replace via edited full decoded JSON tree (diff mode).
    let mut edited_tree = decoded2.clone();
    edited_tree["rows"][1]["atk"] = json!(88);
    let outcome3 = replace(
        &outcome.map,
        &cm,
        &outcome.rom,
        &Replacement {
            id: "items".into(),
            input: ReplaceInput::Json(edited_tree),
        },
    )
    .unwrap();
    assert!(verify(&outcome3.map, &cm, &outcome3.rom).unwrap().ok());
    assert_eq!(outcome3.rom[table_off + 1], 0xAA);
    assert_eq!(outcome3.rom[table_off + 7], 0xBB);
    assert_eq!(outcome3.rom[table_off + 13], 0xCC);
    let ext3 = extract(&outcome3.map, &cm, &outcome3.rom).unwrap();
    let decoded3 = extracted_json(&ext3.files, "items.json");
    assert_eq!(decoded3["rows"][1]["atk"], 88);
}

#[test]
fn ws_data_schema_lut_verify_extract_replace_and_monotonicity_rejection() {
    let mut rom = build_synthetic_rom();
    let lut_off = 0x0200usize;
    let vals: [u16; 4] = [10, 20, 40, 80];
    for (i, v) in vals.iter().enumerate() {
        rom[lut_off + i * 2..lut_off + i * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }
    fix_checksum(&mut rom).unwrap();

    let schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.curve_lut",
        "endian": "little",
        "coverage": "exact",
        "body": {
            "kind": "lut",
            "elem": "u16",
            "count": { "kind": "fixed", "count": 4 },
            "invariants": { "monotonic": "strictly_increasing" }
        }
    });

    let fk_json = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "curve",
            "offset": lut_off,
            "size": 8,
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": {
                "kind": "exe-indexed",
                "params": { "schema": schema }
            }
        })],
    );
    let map = LoadedAssetMap::from_json(fk_json.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap();
    let cm = Charmaps::default();

    assert!(verify(&map, &cm, &rom).unwrap().ok());
    let ext = extract(&map, &cm, &rom).unwrap();
    let decoded = extracted_json(&ext.files, "curve.json");
    assert_eq!(decoded["lut"], json!([10, 20, 40, 80]));

    // Valid strictly-increasing edit succeeds.
    let outcome = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "curve".into(),
            input: ReplaceInput::Json(json!({ "edits": [{ "path": "lut[2]", "value": 55 }] })),
        },
    )
    .unwrap();
    let ext2 = extract(&outcome.map, &cm, &outcome.rom).unwrap();
    assert_eq!(
        extracted_json(&ext2.files, "curve.json")["lut"],
        json!([10, 20, 55, 80])
    );

    // Non-monotonic edit is rejected by formatkit-schema.
    let err = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "curve".into(),
            input: ReplaceInput::Json(json!([{ "path": "lut[2]", "value": 15 }])),
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("monotonic") || err.to_string().contains("bounds"),
        "unexpected error: {err}"
    );
}

#[test]
fn ws_data_schema_pointer_table_verify_extract_and_replace() {
    let mut rom = build_synthetic_rom();
    let pt_off = 0x0300usize;
    // Pointer table at offset 0..4 (2 x u16 LE pointers) + ASCII NUL-terminated strings in pool 4..16:
    //   ptr[0] = 4 -> "CAT\0"
    //   ptr[1] = 8 -> "DOG\0"
    //   bytes 12..16 = 0x00 padding
    let mut table = vec![0u8; 16];
    table[0..2].copy_from_slice(&4u16.to_le_bytes());
    table[2..4].copy_from_slice(&8u16.to_le_bytes());
    table[4..8].copy_from_slice(b"CAT\0");
    table[8..12].copy_from_slice(b"DOG\0");
    rom[pt_off..pt_off + table.len()].copy_from_slice(&table);
    fix_checksum(&mut rom).unwrap();

    let schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.str_ptrs",
        "endian": "little",
        "coverage": "sparse",
        "body": {
            "kind": "pointer_table",
            "index": {
                "table_offset": 0,
                "entry_stride": 2,
                "pointer_width": "u16",
                "count": { "kind": "fixed", "count": 2 },
                "encoding": { "kind": "file_relative" }
            },
            "target": {
                "kind": "terminated_string",
                "terminator": [0],
                "encoding": { "kind": "ascii" }
            },
            "write_policy": {
                "kind": "rebuild_pool",
                "pool_base": 4,
                "pad_byte": 0
            }
        }
    });

    let fk_json = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "labels",
            "offset": pt_off,
            "size": table.len(),
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": {
                "kind": "exe-indexed",
                "params": { "schema": schema }
            }
        })],
    );
    let map = LoadedAssetMap::from_json(fk_json.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap();
    let cm = Charmaps::default();

    assert!(verify(&map, &cm, &rom).unwrap().ok());
    let ext = extract(&map, &cm, &rom).unwrap();
    let decoded = extracted_json(&ext.files, "labels.json");
    assert_eq!(decoded["entries"][0]["text"], "CAT");
    assert_eq!(decoded["entries"][1]["text"], "DOG");

    // Patch entry 0 to a longer string using pool relayout!
    let outcome = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "labels".into(),
            input: ReplaceInput::Json(json!([{ "path": "entries[0]", "value": "TIGER" }])),
        },
    )
    .unwrap();
    assert!(verify(&outcome.map, &cm, &outcome.rom).unwrap().ok());
    let ext2 = extract(&outcome.map, &cm, &outcome.rom).unwrap();
    let decoded2 = extracted_json(&ext2.files, "labels.json");
    assert_eq!(decoded2["entries"][0]["text"], "TIGER");
    assert_eq!(decoded2["entries"][1]["text"], "DOG");
}

#[test]
fn ws_data_schema_segmented_with_framing_verify_extract_and_replace() {
    let mut rom = build_synthetic_rom();
    let off = 0x0400usize;
    // Framing: 2-byte header [0xDE, 0xAD], 10-byte segmented body, 2-byte trailer [0xCA, 0xFE].
    // Segment "header" (offset 0..2): u16 version = 7
    // Segment "weights" (offset 2..10): 4 x u16 LUT [1, 2, 3, 4]
    let mut blob = Vec::new();
    blob.extend_from_slice(&[0xDE, 0xAD]);
    blob.extend_from_slice(&7u16.to_le_bytes());
    for v in [1u16, 2, 3, 4] {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob.extend_from_slice(&[0xCA, 0xFE]);
    rom[off..off + blob.len()].copy_from_slice(&blob);
    fix_checksum(&mut rom).unwrap();

    let schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.segmented_cfg",
        "endian": "little",
        "coverage": "exact",
        "body": {
            "kind": "segmented",
            "segments": [
                {
                    "name": "meta",
                    "offset": 0,
                    "length": 2,
                    "body": {
                        "kind": "sparse_fields",
                        "fields": [
                            { "name": "version", "offset": 0, "field_type": { "kind": "u16" } }
                        ]
                    }
                },
                {
                    "name": "weights",
                    "offset": 2,
                    "length": 8,
                    "body": {
                        "kind": "lut",
                        "elem": "u16",
                        "count": { "kind": "fixed", "count": 4 }
                    }
                }
            ]
        }
    });

    let fk_json = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "cfg",
            "offset": off,
            "size": blob.len(),
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": {
                "kind": "exe-indexed",
                "params": {
                    "schema": schema,
                    "header_bytes": 2,
                    "trailer_bytes": 2
                }
            }
        })],
    );
    let map = LoadedAssetMap::from_json(fk_json.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap();
    let cm = Charmaps::default();

    assert!(verify(&map, &cm, &rom).unwrap().ok());
    let ext = extract(&map, &cm, &rom).unwrap();
    let decoded = extracted_json(&ext.files, "cfg.json");
    assert_eq!(decoded["meta"]["version"], 7);
    assert_eq!(decoded["weights"]["lut"], json!([1, 2, 3, 4]));

    let outcome = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "cfg".into(),
            input: ReplaceInput::Json(json!([
                { "path": "meta.version", "value": 8 },
                { "path": "weights.lut[3]", "value": 9 }
            ])),
        },
    )
    .unwrap();
    assert!(verify(&outcome.map, &cm, &outcome.rom).unwrap().ok());
    // Framing header & trailer preserved verbatim in ROM!
    assert_eq!(&outcome.rom[off..off + 2], &[0xDE, 0xAD]);
    assert_eq!(
        &outcome.rom[off + blob.len() - 2..off + blob.len()],
        &[0xCA, 0xFE]
    );
    let ext2 = extract(&outcome.map, &cm, &outcome.rom).unwrap();
    let decoded2 = extracted_json(&ext2.files, "cfg.json");
    assert_eq!(decoded2["meta"]["version"], 8);
    assert_eq!(decoded2["weights"]["lut"], json!([1, 2, 3, 9]));
}

#[test]
fn ws_data_schema_rejects_unknown_fields_missing_schema_and_bounds_violation() {
    let mut rom = build_synthetic_rom();
    rom[0x0500..0x0504].copy_from_slice(&[200, 0, 10, 0]);
    fix_checksum(&mut rom).unwrap();
    let cm = Charmaps::default();

    // 1. Missing mapping.params.schema on ws.data.schema entry fails load.
    let missing = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "no_schema",
            "offset": 0x0500,
            "size": 4,
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": { "kind": "exe-indexed" }
        })],
    );
    let err = LoadedAssetMap::from_json(missing.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap_err();
    assert!(err.to_string().contains("requires mapping.params.schema"));

    // 2. Strict deny_unknown_fields rejects typos in schema JSON during verify.
    let bad_schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.bad",
        "endian": "little",
        "unknown_extra_key": true,
        "body": {
            "kind": "lut",
            "elem": "u16",
            "count": { "kind": "fixed", "count": 2 }
        }
    });
    let fk_bad = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "bad_schema",
            "offset": 0x0500,
            "size": 4,
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": { "kind": "exe-indexed", "params": { "schema": bad_schema } }
        })],
    );
    let map_bad = LoadedAssetMap::from_json(fk_bad.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap();
    let rep_bad = verify(&map_bad, &cm, &rom).unwrap();
    assert!(!rep_bad.ok());
    assert!(rep_bad.errors[0].message.contains("unknown field"));

    // 3. Out-of-bounds value in ROM fails verify.
    let bounded_schema = json!({
        "schema_version": "formatkit.schema/1",
        "id": "synthetic.bounded",
        "endian": "little",
        "body": {
            "kind": "record_table",
            "stride": 2,
            "count": { "kind": "fixed", "count": 2 },
            "fields": [
                { "name": "val", "offset": 0, "field_type": { "kind": "u16" }, "bounds": { "min": 0, "max": 50 } }
            ]
        }
    });
    let fk_oob = wrap_fk_map(
        &rom,
        vec![json!({
            "id": "oob",
            "offset": 0x0500,
            "size": 4,
            "status": "mapped",
            "format_id": "ws.data.schema",
            "mapping": { "kind": "exe-indexed", "params": { "schema": bounded_schema } }
        })],
    );
    let map_oob = LoadedAssetMap::from_json(fk_oob.to_string().as_bytes())
        .unwrap()
        .to_asset_map()
        .unwrap();
    let rep_oob = verify(&map_oob, &cm, &rom).unwrap();
    assert!(!rep_oob.ok());
    assert!(rep_oob.errors[0].message.contains("bounds"));
}
