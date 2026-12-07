use formatkit_core::Endian;
use formatkit_schema::{
    BodySpec, ByteRange, ChecksumAlgorithm, ChecksumSpec, CountSpec, CoverageMode, FieldEdit,
    FieldSpec, FieldType, GuardSpec, SchemaDoc, SchemaHooks, TextEncoding, TextErrorPolicy,
    TransformSpec, Value as SchemaValue, SCHEMA_VERSION_1,
};
use serde_json::{json, Value as Json};
use std::collections::BTreeMap;
use ws_save::checksum::{
    lane_sum_xor, negate, rolling_pair, rotate_sum_right, scramble_words, xor_sum8, Crc16, Fold,
    Rule, Unit,
};
use ws_save::{Media, OwnerProfile, SaveImage};
use ws_saves::schema_bridge::{
    checksum_spec_from_binding, checksum_spec_from_binding_conditional, cjk_field_encoding,
    decode_via_schema, def_to_schema_doc, def_to_schema_doc_for_len, detect_cjk_encoding,
    migration_tier, patch_via_schema, record_to_schema_doc, schema_field_name,
    translate_checksum_binding, verify_via_schema, MigrationTier, WsSaveHooks,
};
use ws_saves::{DecodeContext, Format};

fn synthetic_v2_def() -> Json {
    json!({
        "schema": "swankit-save-def/2",
        "id": "synthetic_parity",
        "implementation": "generated",
        "media": [{"kind": "cartridge-eeprom", "sizes": [128]}],
        "fields": [
            {
                "name": "level",
                "medium": "cart EEPROM",
                "offset": 0,
                "size": 1,
                "type": "unsigned",
                "encoding": "u8",
                "meaning": "level",
                "confidence": "synthetic",
                "evidence": "synthetic",
                "constraint": {"kind": "unsigned-range", "minimum": 1, "maximum": 99}
            },
            {
                "name": "mode",
                "medium": "cart EEPROM",
                "offset": 2,
                "size": 2,
                "type": "unsigned",
                "encoding": "u16le",
                "meaning": "mode",
                "confidence": "synthetic",
                "evidence": "synthetic",
                "constraint": {"kind": "enum", "values": [0, 2, 4, 8]}
            },
            {
                "name": "score_bcd_le",
                "medium": "cart EEPROM",
                "offset": 4,
                "size": 2,
                "type": "bytes",
                "encoding": "packed BCD",
                "meaning": "score le",
                "confidence": "synthetic",
                "evidence": "synthetic",
                "constraint": {"kind": "packed-bcd", "digits": 3, "byte_order": "little", "minimum": 0, "maximum": 999}
            },
            {
                "name": "score_bcd_be",
                "medium": "cart EEPROM",
                "offset": 6,
                "size": 2,
                "type": "bytes",
                "encoding": "packed BCD",
                "meaning": "score be",
                "confidence": "synthetic",
                "evidence": "synthetic",
                "constraint": {"kind": "packed-bcd", "digits": 3, "byte_order": "big", "minimum": 0, "maximum": 999}
            },
            {
                "name": "mirror_a",
                "medium": "cart EEPROM",
                "offset": 16,
                "size": 4,
                "type": "unsigned",
                "encoding": "u32le",
                "meaning": "mirror a",
                "confidence": "synthetic",
                "evidence": "synthetic"
            },
            {
                "name": "mirror_b",
                "medium": "cart EEPROM",
                "offset": 32,
                "size": 4,
                "type": "unsigned",
                "encoding": "u32le",
                "meaning": "mirror b",
                "confidence": "synthetic",
                "evidence": "synthetic"
            }
        ],
        "copy_groups": [
            {"name": "primary_mirror", "fields": ["mirror_a", "mirror_b"]}
        ],
        "records": [],
        "blocks": [{"field": 4, "redundancy": "copy_group"}],
        "checksums": {},
        "primitives": {},
        "validity": {"policy": "program", "exclude": []},
        "entry": {"mode": "program"},
        "program": {"t": "Module", "body": [], "type_ignores": []}
    })
}

fn primary_size(format: &Format) -> usize {
    let media = format.definition()["media"].as_array().unwrap();
    let has_cart = media.iter().any(|m| {
        matches!(
            m["kind"].as_str(),
            Some("cartridge-sram" | "cartridge-eeprom")
        )
    });
    media
        .iter()
        .filter(|m| !has_cart || m["kind"].as_str() != Some("internal-eeprom"))
        .flat_map(|m| m["sizes"].as_array().into_iter().flatten())
        .filter_map(Json::as_u64)
        .map(|s| s as usize)
        .max()
        .unwrap()
}

#[test]
fn all_bundled_definitions_translate_to_valid_schema_doc() {
    let formats = ws_saves::formats().unwrap();
    assert!(
        formats.len() >= 193,
        "expected at least 193 bundled definitions, found {}",
        formats.len()
    );

    let mut translated_count = 0usize;
    let mut checksum_binding_count = 0usize;
    let mut record_count = 0usize;
    let mut copy_group_count = 0usize;

    for fmt in formats {
        let schema = def_to_schema_doc(fmt)
            .unwrap_or_else(|e| panic!("def_to_schema_doc failed for {}: {e}", fmt.id));
        assert_eq!(schema.schema_version, SCHEMA_VERSION_1);
        assert_eq!(schema.id, fmt.id);
        assert_eq!(schema.coverage, CoverageMode::Sparse);

        match &schema.body {
            BodySpec::SparseFields { fields } => {
                assert_eq!(
                    fields.len(),
                    fmt.fields.len(),
                    "field count mismatch for {}",
                    fmt.id
                );
            }
            other => panic!("expected SparseFields for {}, got {other:?}", fmt.id),
        }

        let schema_groups = schema.copy_groups();
        assert!(
            schema_groups.len() <= fmt.copy_groups().len(),
            "unexpected extra copy_groups in schema for {}",
            fmt.id
        );
        for legacy_group in fmt.copy_groups() {
            let covered = schema_groups.iter().any(|sg| {
                sg.slots.len() == legacy_group.fields.len()
                    && legacy_group
                        .fields
                        .iter()
                        .zip(&sg.slots)
                        .all(|(&fi, slot)| {
                            let f = &fmt.fields[fi];
                            f.offset >= slot.offset
                                && f.offset + f.size <= slot.offset + slot.length
                        })
            });
            assert!(
                covered,
                "copy_group `{}` not covered by schema slots for {}",
                legacy_group.name, fmt.id
            );
            copy_group_count += 1;
        }

        if let Some(checksums) = fmt.definition()["checksums"].as_object() {
            for (name, binding) in checksums {
                translate_checksum_binding(name, binding).unwrap_or_else(|e| {
                    panic!(
                        "checksum binding `{name}` failed to translate for {}: {e}",
                        fmt.id
                    )
                });
                checksum_binding_count += 1;
            }
        }

        for (rec_name, width) in &fmt.records {
            let rec_schema = record_to_schema_doc(fmt, rec_name, 0, CountSpec::Fixed { count: 1 })
                .unwrap_or_else(|e| {
                    panic!(
                        "record `{rec_name}` failed to translate for {}: {e}",
                        fmt.id
                    )
                });
            match &rec_schema.body {
                BodySpec::RecordTable { stride, .. } => assert_eq!(*stride, *width),
                other => panic!("expected RecordTable, got {other:?}"),
            }
            record_count += 1;
        }

        let serialized = serde_json::to_string(&schema).unwrap();
        let round_tripped: SchemaDoc = serde_json::from_str(&serialized).unwrap();
        assert_eq!(schema, round_tripped);

        translated_count += 1;
    }

    assert_eq!(translated_count, formats.len());
    assert!(checksum_binding_count >= 37);
    assert!(record_count >= 200);
    assert!(copy_group_count >= 100);
}

#[test]
fn differential_field_decode_parity_across_all_bundled_definitions() {
    let ctx = DecodeContext::default();
    for fmt in ws_saves::formats().unwrap() {
        let size = primary_size(fmt);
        let mut buf: Vec<u8> = (0..size)
            .map(|i| {
                let hi = ((i / 10) % 10) as u8;
                let lo = (i % 10) as u8;
                (hi << 4) | lo
            })
            .collect();

        let schema = def_to_schema_doc_for_len(fmt, size).unwrap();
        let BodySpec::SparseFields { fields } = &schema.body else {
            panic!("expected SparseFields");
        };
        let included_names: std::collections::HashSet<&str> =
            fields.iter().map(|f| f.name.as_str()).collect();

        // Populate constrained fields with valid values so schema decode passes bounds checks.
        for (idx, field) in fmt.fields.iter().enumerate() {
            let name = schema_field_name(fmt, idx).unwrap();
            if !included_names.contains(name.as_str()) {
                continue;
            }
            if let Some(constraint) = fmt.definition()["fields"][idx].get("constraint") {
                match constraint["kind"].as_str() {
                    Some("unsigned-range") => {
                        let min = constraint["minimum"].as_u64().unwrap();
                        field.write(&mut buf, &json!(min)).unwrap();
                    }
                    Some("enum") => {
                        let first = constraint["values"][0].as_u64().unwrap();
                        field.write(&mut buf, &json!(first)).unwrap();
                    }
                    Some("packed-bcd") => {
                        let min = constraint["minimum"].as_u64().unwrap();
                        let order = constraint["byte_order"].as_str().unwrap();
                        let endian = if order == "big" {
                            Endian::Big
                        } else {
                            Endian::Little
                        };
                        let mut bcd = vec![0u8; field.size];
                        formatkit_layout::encode_packed_bcd(min, &mut bcd, endian).unwrap();
                        let arr = Json::Array(bcd.into_iter().map(|b| json!(b)).collect());
                        field.write(&mut buf, &arr).unwrap();
                    }
                    _ => {}
                }
            }
        }

        let decoded = decode_via_schema(fmt, &buf, &ctx)
            .unwrap_or_else(|e| panic!("decode_via_schema failed for {}: {e}", fmt.id));
        let obj = decoded.value.as_object().expect("decoded root object");

        for (idx, field) in fmt.fields.iter().enumerate() {
            let name = schema_field_name(fmt, idx).unwrap();
            if !included_names.contains(name.as_str()) {
                continue;
            }
            let legacy_val = field.read(&buf).unwrap();
            let schema_val = obj
                .get(&name)
                .unwrap_or_else(|| panic!("missing field `{name}` in decoded {}", fmt.id));

            let is_packed_bcd = fmt.definition()["fields"][idx]
                .get("constraint")
                .and_then(|c| c.get("kind"))
                .and_then(Json::as_str)
                == Some("packed-bcd");

            let format_cjk = detect_cjk_encoding(fmt);
            if is_packed_bcd {
                // Schema decodes PackedBcd as Value::UInt; verify it matches raw BCD bytes.
                let raw_bytes: Vec<u8> = legacy_val
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_u64().unwrap() as u8)
                    .collect();
                let order = fmt.definition()["fields"][idx]["constraint"]["byte_order"]
                    .as_str()
                    .unwrap();
                let endian = if order == "big" {
                    Endian::Big
                } else {
                    Endian::Little
                };
                let expected = formatkit_layout::decode_packed_bcd(&raw_bytes, endian).unwrap();
                assert_eq!(
                    schema_val.as_u64(),
                    Some(expected),
                    "PackedBcd mismatch on {} field `{name}`",
                    fmt.id
                );
            } else if let Some(cjk_enc) = cjk_field_encoding(field, format_cjk.as_ref()) {
                // Schema decodes CJK FixedString with TextErrorPolicy::Replace; verify parity.
                let raw_bytes: Vec<u8> = legacy_val
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_u64().unwrap() as u8)
                    .collect();
                let mut trimmed = raw_bytes.as_slice();
                while trimmed.last() == Some(&0) {
                    trimmed = &trimmed[..trimmed.len() - 1];
                }
                let expected = match cjk_enc {
                    TextEncoding::ShiftJis => {
                        formatkit_core::text::decode_shift_jis_jis0208_lossy(trimmed)
                    }
                    TextEncoding::Cp932 => formatkit_core::text::decode_cp932_lossy(trimmed),
                    _ => unreachable!("unexpected CJK field encoding"),
                };
                assert_eq!(
                    schema_val.as_str(),
                    Some(expected.as_str()),
                    "CJK FixedString mismatch on {} field `{name}`",
                    fmt.id
                );
            } else {
                assert_eq!(
                    schema_val.to_json(),
                    legacy_val,
                    "field decode mismatch on {} field `{name}`",
                    fmt.id
                );
            }
        }
    }
}

#[test]
fn differential_constraint_enforcement_parity() {
    let fmt = Format::from_json(&synthetic_v2_def().to_string()).unwrap();
    let ctx = DecodeContext::default();
    let mut base = vec![0u8; 128];
    base[0] = 1; // valid level
    base[2] = 2; // valid enum mode

    // Valid edits: schema path vs legacy Field::write + validate_field_value
    let valid_cases: &[(usize, Json)] = &[
        (0, json!(50)),
        (1, json!(8)),
        (2, json!([0x45, 0x03])), // 345 little-endian BCD (3 digits)
        (3, json!([0x06, 0x78])), // 678 big-endian BCD (3 digits)
    ];
    for (idx, val) in valid_cases {
        let mut via_format = base.clone();
        fmt.set_field(&mut via_format, *idx, val).unwrap();

        let mut via_legacy = base.clone();
        fmt.validate_field_value(*idx, val).unwrap();
        fmt.fields[*idx].write(&mut via_legacy, val).unwrap();

        assert_eq!(via_format, via_legacy, "bit mismatch on field {idx}");
    }

    // Invalid edits: rejected identically by both paths, leaving buffer untouched
    let invalid_cases: &[(usize, Json)] = &[
        (0, json!(0)),
        (0, json!(100)),
        (0, json!(256)),
        (1, json!(3)),
        (2, json!([0x30, 0x12])), // nonzero high-nibble padding for 3 digits
        (2, json!([0x9a, 0x00])), // invalid BCD nibble
        (3, json!([0x12, 0x30])), // nonzero high-nibble padding (BE)
    ];
    for (idx, val) in invalid_cases {
        let mut buf = base.clone();
        assert!(fmt.validate_field_value(*idx, val).is_err());
        assert!(fmt.set_field(&mut buf, *idx, val).is_err());
        assert_eq!(buf, base, "failed edit mutated buffer on field {idx}");
    }

    // Verify report passes on valid image
    let mut valid_img = base.clone();
    fmt.set_field(&mut valid_img, 0, &json!(42)).unwrap();
    fmt.set_field(&mut valid_img, 1, &json!(4)).unwrap();
    fmt.set_field(&mut valid_img, 2, &json!([0x23, 0x01]))
        .unwrap();
    fmt.set_field(&mut valid_img, 3, &json!([0x01, 0x23]))
        .unwrap();
    let report = verify_via_schema(&fmt, &valid_img, &ctx).unwrap();
    assert!(
        report.ok,
        "unexpected verification issues: {:?}",
        report.issues
    );
}

#[test]
fn differential_copy_group_mirror_sync_parity() {
    let ctx = DecodeContext::default();

    // 1. Synthetic CopyGroup parity & conflict rejection
    let fmt = Format::from_json(&synthetic_v2_def().to_string()).unwrap();
    let mut orig = vec![0u8; 128];
    orig[0] = 1;
    let edit = FieldEdit::new("mirror_a", SchemaValue::UInt(0x1122_3344));
    let patched = patch_via_schema(&fmt, &orig, &[edit], &ctx).unwrap();

    let mut legacy = orig.clone();
    fmt.fields[4]
        .write(&mut legacy, &json!(0x1122_3344u32))
        .unwrap();
    fmt.fields[5]
        .write(&mut legacy, &json!(0x1122_3344u32))
        .unwrap();
    assert_eq!(patched, legacy);

    // Conflicting edits to two members of the same CopyGroup must fail
    let conflict = patch_via_schema(
        &fmt,
        &orig,
        &[
            FieldEdit::new("mirror_a", SchemaValue::UInt(1)),
            FieldEdit::new("mirror_b", SchemaValue::UInt(2)),
        ],
        &ctx,
    );
    assert!(conflict.is_err());

    // 2. Bundled CopyGroup definitions parity
    let mut tested_groups = 0usize;
    for bundled in ws_saves::formats().unwrap() {
        if bundled.copy_groups().is_empty() {
            continue;
        }
        let size = primary_size(bundled);
        let orig = vec![0x5Au8; size];
        for group in bundled.copy_groups() {
            let first_idx = group.fields[0];
            let f = &bundled.fields[first_idx];
            if f.offset + f.size > size {
                continue;
            }
            // Skip fields with constraints that reject our probe value, pick a simple value
            let (schema_val, json_val) = match (f.size, f.encoding.as_str()) {
                (1, "u8") => (SchemaValue::UInt(1), json!(1)),
                (2, "u16le") => (SchemaValue::UInt(1), json!(1)),
                (4, "u32le") => (SchemaValue::UInt(1), json!(1)),
                _ => {
                    let bytes = vec![0x33u8; f.size];
                    let j = Json::Array(bytes.iter().map(|&b| json!(b)).collect());
                    (SchemaValue::Bytes(bytes), j)
                }
            };
            if bundled.validate_field_value(first_idx, &json_val).is_err() {
                continue;
            }
            let first_name = schema_field_name(bundled, first_idx).unwrap();
            let patched = patch_via_schema(
                bundled,
                &orig,
                &[FieldEdit::new(first_name, schema_val)],
                &ctx,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "patch_via_schema failed for {} copy_group `{}`: {e}",
                    bundled.id, group.name
                )
            });

            let mut legacy = orig.clone();
            for &member_idx in &group.fields {
                bundled.fields[member_idx]
                    .write(&mut legacy, &json_val)
                    .unwrap();
            }
            assert_eq!(
                patched, legacy,
                "CopyGroup `{}` mirror sync mismatch in {}",
                group.name, bundled.id
            );
            tested_groups += 1;
        }
    }
    assert!(
        tested_groups > 0,
        "expected bundled CopyGroups to be tested"
    );
}

#[test]
fn differential_checksum_verification_and_resigning_parity() {
    let hooks = WsSaveHooks::new();

    // Test all fold & crc16 binding shapes against ws_save::checksum
    let payload: Vec<u8> = (0u8..64)
        .map(|i| i.wrapping_mul(31).wrapping_add(7))
        .collect();

    let fold_cases: &[(&str, Json, Rule)] = &[
        (
            "sum8",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"byte","fold":"sum","bits":8,"seed":0,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Byte,
                fold: Fold::Sum,
                bits: 8,
                seed: 0,
                xor_out: 0,
                offset_base: 0,
            },
        ),
        (
            "xor8",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"byte","fold":"xor","bits":8,"seed":0,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Byte,
                fold: Fold::Xor,
                bits: 8,
                seed: 0,
                xor_out: 0,
                offset_base: 0,
            },
        ),
        (
            "sum16",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"byte","fold":"sum","bits":16,"seed":0,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Byte,
                fold: Fold::Sum,
                bits: 16,
                seed: 0,
                xor_out: 0,
                offset_base: 0,
            },
        ),
        (
            "sum_u16le",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"word-le","fold":"sum","bits":16,"seed":0,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Word(Endian::Little),
                fold: Fold::Sum,
                bits: 16,
                seed: 0,
                xor_out: 0,
                offset_base: 0,
            },
        ),
        (
            "xor16_seeded",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"word-le","fold":"xor","bits":16,"seed":60,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Word(Endian::Little),
                fold: Fold::Xor,
                bits: 16,
                seed: 60,
                xor_out: 0,
                offset_base: 0,
            },
        ),
        (
            "sum32",
            json!({"algorithm":"fold","library":"ws-save","parameters":{"unit":"byte","fold":"sum","bits":32,"seed":0,"xor_out":0,"offset_base":0}}),
            Rule {
                unit: Unit::Byte,
                fold: Fold::Sum,
                bits: 32,
                seed: 0,
                xor_out: 0,
                offset_base: 0,
            },
        ),
    ];

    for (name, binding, rule) in fold_cases {
        let mut buf = payload.clone();
        buf.extend_from_slice(&[0u8; 4]);
        let spec =
            checksum_spec_from_binding(name, binding, vec![ByteRange::new(0, 64)], 64, false)
                .unwrap();
        let expected_u64 = rule.compute(&payload).unwrap();
        let expected_bytes = expected_u64.to_le_bytes()[..spec.stored_width].to_vec();

        let computed =
            formatkit_schema::compute_checksum(&spec, &buf, Endian::Little, &hooks).unwrap();
        assert_eq!(computed, expected_bytes, "fold checksum `{name}` mismatch");

        let mut schema = SchemaDoc::new(
            format!("test_{name}"),
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![FieldSpec::new("val", 0, FieldType::U8)],
            },
        );
        schema.checksums.push(spec);

        // Write an intentionally wrong checksum byte -> verify fails
        buf[64] = expected_bytes[0] ^ 0xFF;
        assert!(!formatkit_schema::verify(&schema, &buf, &hooks).ok);

        // Patch updates field AND re-signs checksum
        let patched = formatkit_schema::patch(
            &schema,
            &buf,
            &[FieldEdit::new("val", SchemaValue::UInt(0xAB))],
            &hooks,
        )
        .unwrap();
        assert!(formatkit_schema::verify(&schema, &patched, &hooks).ok);
        let recomputed = rule.compute(&patched[..64]).unwrap();
        assert_eq!(
            &patched[64..64 + schema.checksums[0].stored_width],
            &recomputed.to_le_bytes()[..schema.checksums[0].stored_width]
        );
    }

    let crc_cases: &[(&str, Json, Crc16)] = &[
        (
            "crc16_kermit",
            json!({"algorithm":"crc16","library":"ws-save","parameters":{"polynomial":0x8408,"seed":0,"xor_out":0,"swap_bytes":false}}),
            Crc16::KERMIT,
        ),
        (
            "crc16_x25",
            json!({"algorithm":"crc16","library":"ws-save","parameters":{"polynomial":0x8408,"seed":0xffff,"xor_out":0xffff,"swap_bytes":false}}),
            Crc16::X25,
        ),
        (
            "crc16_kermit_swapped",
            json!({"algorithm":"crc16","library":"ws-save","parameters":{"polynomial":0x8408,"seed":0,"xor_out":0,"swap_bytes":true}}),
            Crc16 {
                polynomial: 0x8408,
                seed: 0,
                xor_out: 0,
                swap_bytes: true,
            },
        ),
    ];

    for (name, binding, crc) in crc_cases {
        let mut buf = payload.clone();
        buf.extend_from_slice(&[0u8; 2]);
        let spec =
            checksum_spec_from_binding(name, binding, vec![ByteRange::new(0, 64)], 64, false)
                .unwrap();
        let expected = crc.compute(&payload).to_le_bytes().to_vec();
        let computed =
            formatkit_schema::compute_checksum(&spec, &buf, Endian::Little, &hooks).unwrap();
        assert_eq!(computed, expected, "crc16 checksum `{name}` mismatch");
    }

    // DigestProvider SHA-1 and SHA-256 verification and re-signing
    for (alg, width) in [("sha1", 20usize), ("sha256", 32usize)] {
        let mut buf = vec![0u8; 64 + width];
        buf[..64].copy_from_slice(&payload);
        let mut schema = SchemaDoc::new(
            format!("test_{alg}"),
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![FieldSpec::new("byte0", 0, FieldType::U8)],
            },
        );
        schema.checksums.push(ChecksumSpec {
            name: alg.into(),
            algorithm: ChecksumAlgorithm::Digest {
                algorithm: alg.into(),
                salt: None,
                salt_suffix: None,
                key: None,
            },
            covered_ranges: vec![ByteRange::new(0, 64)],
            stored_offset: 64,
            stored_width: width,
            endian: None,
            zero_stored_field: false,
            seed: None,
            xor_out: None,
            condition: None,
        });
        let signed = formatkit_schema::patch(
            &schema,
            &buf,
            &[FieldEdit::new("byte0", SchemaValue::UInt(0x42))],
            &hooks,
        )
        .unwrap();
        let report = formatkit_schema::verify(&schema, &signed, &hooks);
        assert!(report.ok, "{alg} verify failed: {:?}", report.issues);
    }
}

#[test]
fn hooks_transforms_charmap_and_context_validator_roundtrip() {
    // 1. xor-rotate-feedback reversible transform via SchemaDoc
    let mut params = BTreeMap::new();
    params.insert("bits".into(), "16".into());
    params.insert("feedback_bit".into(), "1".into());
    params.insert("xor_mask".into(), "0x0035".into());
    params.insert("rounds_base".into(), "1".into());
    params.insert("rounds_step".into(), "1".into());
    params.insert("offset".into(), "0".into());
    params.insert("length".into(), "8".into());

    let mut xform_schema = SchemaDoc::new(
        "test_xor_rotate",
        Endian::Little,
        BodySpec::SparseFields {
            fields: vec![
                FieldSpec::new("w0", 0, FieldType::U16),
                FieldSpec::new("w1", 2, FieldType::U16),
            ],
        },
    );
    xform_schema.transforms.push(TransformSpec::Hook {
        name: "ws_xor_rotate_feedback".into(),
        params: params.clone(),
    });

    let hooks = WsSaveHooks::new();
    let plain = vec![0x34, 0x12, 0x78, 0x56, 0x9A, 0xBC, 0xDE, 0xF0, 0xAA, 0xBB];
    let encoded = hooks
        .transform_reverse("ws_xor_rotate_feedback", &plain, &params)
        .unwrap();
    assert_ne!(encoded[..8], plain[..8]);
    assert_eq!(encoded[8..], plain[8..]); // untouched tail preserved

    let decoded = formatkit_schema::decode(&xform_schema, &encoded, &hooks).unwrap();
    assert_eq!(
        decoded.value.as_object().unwrap()["w0"].as_u64(),
        Some(0x1234)
    );
    assert_eq!(
        decoded.value.as_object().unwrap()["w1"].as_u64(),
        Some(0x5678)
    );

    let patched_encoded = formatkit_schema::patch(
        &xform_schema,
        &encoded,
        &[FieldEdit::new("w0", SchemaValue::UInt(0x9999))],
        &hooks,
    )
    .unwrap();
    let redecoded = formatkit_schema::decode(&xform_schema, &patched_encoded, &hooks).unwrap();
    assert_eq!(
        redecoded.value.as_object().unwrap()["w0"].as_u64(),
        Some(0x9999)
    );
    assert_eq!(
        redecoded.value.as_object().unwrap()["w1"].as_u64(),
        Some(0x5678)
    );
    assert_eq!(patched_encoded[8..], plain[8..]);

    // 2. scramble_words forward + reverse parity against ws_save::checksum::scramble_words
    let mut scram_params = BTreeMap::new();
    scram_params.insert("order".into(), "2,0,3,1".into());
    scram_params.insert("masks".into(), "0x1111,0x2222,0x3333,0x4444".into());
    let sample = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
    let expected_scram =
        scramble_words(&sample, &[2, 0, 3, 1], &[0x1111, 0x2222, 0x3333, 0x4444]).unwrap();
    let fwd = hooks
        .transform_forward("ws_scramble_words", &sample, &scram_params)
        .unwrap();
    assert_eq!(fwd, expected_scram);
    let rev = hooks
        .transform_reverse("ws_scramble_words", &fwd, &scram_params)
        .unwrap();
    assert_eq!(rev, sample);

    // 3. ws_owner charmap parity against ws_save::OwnerProfile
    let mut ieep = vec![0u8; 128];
    // "SWAN-01" -> S=29, W=33, A=11, N=24, -=40, 0=1, 1=2
    let name_codes = [29u8, 33, 11, 24, 40, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    ieep[0x60..0x70].copy_from_slice(&name_codes);
    let profile =
        OwnerProfile::parse(&SaveImage::parse(Media::InternalMono, &ieep).unwrap()).unwrap();

    let owner_schema = SchemaDoc::new(
        "owner_name_check",
        Endian::Little,
        BodySpec::SparseFields {
            fields: vec![FieldSpec::new(
                "name",
                0x60,
                FieldType::FixedString {
                    len: 16,
                    encoding: TextEncoding::Charmap {
                        name: "ws_owner".into(),
                    },
                    pad: 0,
                    trim: true,
                    on_error: TextErrorPolicy::Strict,
                },
            )],
        },
    );
    let decoded_owner = formatkit_schema::decode(&owner_schema, &ieep, &hooks).unwrap();
    assert_eq!(
        decoded_owner.value.as_object().unwrap()["name"].as_str(),
        Some(profile.name.as_str())
    );

    // 4. Context-aware validator hook
    let mut val_schema = SchemaDoc::new(
        "ctx_check",
        Endian::Little,
        BodySpec::SparseFields {
            fields: vec![FieldSpec::new("id", 0, FieldType::U8)],
        },
    );
    val_schema.metadata.validator_hook = Some("ws_require_table:lookup_tbl".into());
    let empty_ctx = DecodeContext::default();
    let report_missing =
        formatkit_schema::verify(&val_schema, &[7u8], &WsSaveHooks::with_context(&empty_ctx));
    assert!(!report_missing.ok);

    let mut populated_ctx = DecodeContext::default();
    populated_ctx
        .tables
        .insert("lookup_tbl".into(), vec![1, 2, 3, 4]);
    let report_present = formatkit_schema::verify(
        &val_schema,
        &[7u8],
        &WsSaveHooks::with_context(&populated_ctx),
    );
    assert!(report_present.ok);
}

#[test]
fn differential_record_table_parity() {
    let hooks = WsSaveHooks::new();
    let mut tested_records = 0usize;
    for fmt in ws_saves::formats().unwrap() {
        for (rec_name, width) in &fmt.records {
            let count = 3usize;
            let start = 16usize;
            let buf: Vec<u8> = (0..start + width * count)
                .map(|i| ((i * 29 + 5) & 0xFF) as u8)
                .collect();
            let rec_schema =
                record_to_schema_doc(fmt, rec_name, start, CountSpec::Fixed { count }).unwrap();
            let decoded = formatkit_schema::decode(&rec_schema, &buf, &hooks)
                .unwrap_or_else(|e| panic!("record decode failed for {}::{rec_name}: {e}", fmt.id));
            let rows = decoded
                .value
                .as_object()
                .and_then(|o| o.get("rows"))
                .and_then(|r| r.as_array())
                .expect("record table rows");
            assert_eq!(rows.len(), count);
            for (row_idx, row) in rows.iter().enumerate() {
                let raw_row = fmt.record(&buf, rec_name, start, row_idx).unwrap();
                assert_eq!(raw_row.len(), *width);
                let row_obj = row.as_object().expect("row object");
                if let BodySpec::RecordTable { fields, .. } = &rec_schema.body {
                    for f in fields {
                        if let FieldType::U8 = f.field_type {
                            assert_eq!(
                                row_obj[&f.name].as_u64(),
                                Some(u64::from(raw_row[f.offset]))
                            );
                        }
                    }
                }
            }
            tested_records += 1;
        }
    }
    assert!(tested_records >= 200);
}

#[test]
fn ws_save_hooks_checksum_algorithms_parity() {
    let hooks = WsSaveHooks::new();
    let payload: Vec<u8> = (0..64).map(|i| ((i * 53 + 17) & 0xFF) as u8).collect();

    // Helper: sign + verify + corrupt + re-sign a 68-byte buffer (64B payload + 4B checksum slot).
    let check_hook = |alg: ChecksumAlgorithm, width: usize, endian: Endian, expected_u64: u64| {
        let mut buf = vec![0u8; 68];
        buf[..64].copy_from_slice(&payload);
        let mut schema = SchemaDoc::new(
            "hook_checksum_test",
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![FieldSpec::new("first_byte", 0, FieldType::U8)],
            },
        );
        schema.checksums.push(ChecksumSpec {
            name: "ck".into(),
            algorithm: alg,
            covered_ranges: vec![ByteRange::new(0, 64)],
            stored_offset: 64,
            stored_width: width,
            endian: Some(endian),
            zero_stored_field: false,
            seed: None,
            xor_out: None,
            condition: None,
        });

        let signed = formatkit_schema::patch(&schema, &buf, &[], &hooks).unwrap();
        let stored_val = match (width, endian) {
            (1, _) => u64::from(signed[64]),
            (2, Endian::Little) => u64::from(u16::from_le_bytes([signed[64], signed[65]])),
            (2, Endian::Big) => u64::from(u16::from_be_bytes([signed[64], signed[65]])),
            (4, Endian::Little) => {
                u64::from(u32::from_le_bytes(signed[64..68].try_into().unwrap()))
            }
            (4, Endian::Big) => u64::from(u32::from_be_bytes(signed[64..68].try_into().unwrap())),
            _ => unreachable!(),
        };
        assert_eq!(stored_val, expected_u64);
        assert!(formatkit_schema::verify(&schema, &signed, &hooks).ok);

        // Corrupt a payload byte -> verify must fail.
        let mut corrupt = signed.clone();
        corrupt[7] ^= 0x5A;
        assert!(!formatkit_schema::verify(&schema, &corrupt, &hooks).ok);

        // Re-sign via patch -> verify passes and untouched bytes are preserved.
        let resigned = formatkit_schema::patch(&schema, &corrupt, &[], &hooks).unwrap();
        assert!(formatkit_schema::verify(&schema, &resigned, &hooks).ok);
        assert_eq!(&resigned[..64], &corrupt[..64]);
    };

    // 1. xor_sum8
    check_hook(
        ChecksumAlgorithm::Hook {
            name: "ws_xor_sum8".into(),
            params: None,
        },
        2,
        Endian::Little,
        u64::from(xor_sum8(&payload)),
    );

    // 2. lane_sum_xor
    check_hook(
        ChecksumAlgorithm::Hook {
            name: "ws_lane_sum_xor".into(),
            params: None,
        },
        2,
        Endian::Little,
        u64::from(lane_sum_xor(&payload).unwrap()),
    );

    // 3. rolling_pair
    check_hook(
        ChecksumAlgorithm::Hook {
            name: "ws_rolling_pair".into(),
            params: None,
        },
        2,
        Endian::Little,
        u64::from(rolling_pair(&payload)),
    );

    // 4. rotate_sum_right
    check_hook(
        ChecksumAlgorithm::Hook {
            name: "ws_rotate_sum_right".into(),
            params: None,
        },
        2,
        Endian::Little,
        u64::from(rotate_sum_right(&payload).unwrap()),
    );

    // 5. WeightedOffset (with nonzero offset_base)
    let weighted_expected = Rule {
        unit: Unit::Byte,
        fold: Fold::WeightedOffset,
        bits: 16,
        seed: 0x1234,
        xor_out: 0x00FF,
        offset_base: 1,
    }
    .compute(&payload)
    .unwrap();
    let weighted_binding = json!({
        "algorithm": "fold",
        "parameters": {
            "unit": "byte",
            "fold": "weighted_offset",
            "bits": 16,
            "seed": 0x1234,
            "xor_out": 0x00FF,
            "offset_base": 1
        }
    });
    let weighted_translated = translate_checksum_binding("weighted", &weighted_binding).unwrap();
    check_hook(
        weighted_translated.algorithm,
        weighted_translated.stored_width,
        weighted_translated.endian,
        weighted_expected,
    );

    // 6. RotateThenSum
    let rts_expected = Rule {
        unit: Unit::Byte,
        fold: Fold::RotateThenSum(3),
        bits: 16,
        seed: 0,
        xor_out: 0,
        offset_base: 0,
    }
    .compute(&payload)
    .unwrap();
    let rts_binding = json!({
        "algorithm": "fold",
        "parameters": {
            "unit": "byte",
            "fold": "rotate_then_sum",
            "rotate": 3,
            "bits": 16
        }
    });
    let rts_translated = translate_checksum_binding("rts", &rts_binding).unwrap();
    check_hook(
        rts_translated.algorithm,
        rts_translated.stored_width,
        rts_translated.endian,
        rts_expected,
    );

    // 7. SumThenRotate + negate
    let str_raw = Rule {
        unit: Unit::Word(Endian::Big),
        fold: Fold::SumThenRotate(5),
        bits: 16,
        seed: 0x00AA,
        xor_out: 0,
        offset_base: 0,
    }
    .compute(&payload)
    .unwrap();
    let str_expected = negate(str_raw, 16).unwrap();
    let str_binding = json!({
        "algorithm": "fold",
        "parameters": {
            "unit": "word-be",
            "fold": "sum_then_rotate",
            "rotate": 5,
            "bits": 16,
            "seed": 0x00AA,
            "negate": true
        }
    });
    let str_translated = translate_checksum_binding("str_neg", &str_binding).unwrap();
    check_hook(
        str_translated.algorithm,
        str_translated.stored_width,
        str_translated.endian,
        str_expected,
    );

    // 8. ws_crc16 hook (X-25 preset)
    check_hook(
        ChecksumAlgorithm::Hook {
            name: "ws_crc16".into(),
            params: Some(SchemaValue::Object(BTreeMap::from([(
                "preset".into(),
                SchemaValue::String("x25".into()),
            )]))),
        },
        2,
        Endian::Little,
        u64::from(Crc16::X25.compute(&payload)),
    );
}

#[test]
fn conditional_checksum_multi_slot_parity() {
    let hooks = WsSaveHooks::new();
    let slot_len = 32usize;
    let magic = b"SV";
    let binding = json!({
        "algorithm": "fold",
        "parameters": {
            "unit": "byte",
            "fold": "sum",
            "bits": 16,
            "seed": 0x55AA,
            "xor_out": 0,
            "offset_base": 0
        }
    });

    let mut schema = SchemaDoc::new(
        "multi_slot_conditional",
        Endian::Little,
        BodySpec::SparseFields {
            fields: vec![
                FieldSpec::new("slot0_hp", 4, FieldType::U16),
                FieldSpec::new("slot1_hp", slot_len + 4, FieldType::U16),
                FieldSpec::new("slot2_hp", 2 * slot_len + 4, FieldType::U16),
            ],
        },
    );
    for slot_idx in 0..3usize {
        let base = slot_idx * slot_len;
        let spec = checksum_spec_from_binding_conditional(
            &format!("slot{slot_idx}_ck"),
            &binding,
            vec![ByteRange::new(base, base + slot_len - 2)],
            base + slot_len - 2,
            false,
            Some(GuardSpec::Magic {
                offset: base,
                bytes: magic.to_vec(),
            }),
        )
        .unwrap();
        schema.checksums.push(spec);
    }

    // Slot 0 active; slots 1 & 2 empty all-zero.
    let mut img = vec![0u8; slot_len * 3];
    img[0..2].copy_from_slice(magic);
    img[4..6].copy_from_slice(&250u16.to_le_bytes());

    let signed = formatkit_schema::patch(
        &schema,
        &img,
        &[FieldEdit::new("slot0_hp", SchemaValue::UInt(999))],
        &hooks,
    )
    .unwrap();

    // Active slot 0 is signed and verified; inactive slots 1 & 2 remain 100% all-zero!
    assert!(formatkit_schema::verify(&schema, &signed, &hooks).ok);
    assert!(signed[slot_len..].iter().all(|&b| b == 0));

    // Corrupting active slot 0 must fail verification.
    let mut corrupt = signed.clone();
    corrupt[8] ^= 0xFF;
    assert!(!formatkit_schema::verify(&schema, &corrupt, &hooks).ok);

    // Activating slot 1 without signing it must fail verification, then patch signs slots 0 & 1
    // while leaving slot 2 all-zero.
    let mut with_slot1 = signed.clone();
    with_slot1[slot_len..slot_len + 2].copy_from_slice(magic);
    with_slot1[slot_len + 4..slot_len + 6].copy_from_slice(&500u16.to_le_bytes());
    assert!(!formatkit_schema::verify(&schema, &with_slot1, &hooks).ok);
    let resigned = formatkit_schema::patch(&schema, &with_slot1, &[], &hooks).unwrap();
    assert!(formatkit_schema::verify(&schema, &resigned, &hooks).ok);
    assert!(resigned[2 * slot_len..].iter().all(|&b| b == 0));
}

#[test]
fn packed_bcd_partial_digit_padding_parity() {
    let fmt = Format::from_json(&synthetic_v2_def().to_string()).unwrap();
    let hooks = WsSaveHooks::new();
    let schema = fmt.schema_doc_for_len(128).unwrap();

    // Verify def_to_schema_doc emits `digits: Some(3)` for 3-digit BCD fields.
    let BodySpec::SparseFields { fields } = &schema.body else {
        panic!("expected SparseFields");
    };
    let bcd_le = fields.iter().find(|f| f.name == "score_bcd_le").unwrap();
    assert_eq!(
        bcd_le.field_type,
        FieldType::PackedBcd {
            bytes: 2,
            digits: Some(3)
        }
    );

    // Valid 3-digit LE & BE BCD values pass both decode and patch.
    let mut valid_buf = vec![0u8; 128];
    valid_buf[0] = 1;
    valid_buf[2] = 2;
    valid_buf[4..6].copy_from_slice(&[0x56, 0x04]); // 456 LE
    valid_buf[6..8].copy_from_slice(&[0x07, 0x89]); // 789 BE
    let decoded = fmt.decode_schema(&valid_buf).unwrap();
    let obj = decoded.value.as_object().unwrap();
    assert_eq!(obj["score_bcd_le"].as_u64(), Some(456));
    assert_eq!(obj["score_bcd_be"].as_u64(), Some(789));

    // Nonzero high-nibble padding digit (1456 in 3-digit BCD) must be rejected on decode AND patch!
    let mut bad_pad = valid_buf.clone();
    bad_pad[4..6].copy_from_slice(&[0x56, 0x14]); // high nibble = 1 != 0
    assert!(formatkit_schema::decode(&schema, &bad_pad, &hooks).is_err());
    assert!(fmt.set_field(&mut valid_buf.clone(), 2, &json!([0x56, 0x14])).is_err());
    assert!(fmt
        .patch_schema(
            &valid_buf,
            &[FieldEdit::new("score_bcd_le", SchemaValue::UInt(1000))]
        )
        .is_err());
}

#[test]
fn cjk_text_encodings_and_replace_policy_parity() {
    let hooks = WsSaveHooks::new();

    // 1. Round-trip + lossy replacement for ShiftJis, Cp932, and EucJp.
    type CjkCase<'a> = (&'a str, TextEncoding, &'a [u8], &'a str, &'a [u8]);
    let cases: &[CjkCase<'_>] = &[
        (
            "sjis",
            TextEncoding::ShiftJis,
            &[0x82, 0xA0, 0x82, 0xA2, 0x00, 0x00, 0x00, 0x00],
            "あい",
            &[0x82, 0xA0, 0xFF, 0x82, 0xA2, 0x00, 0x00, 0x00],
        ),
        (
            "cp932",
            TextEncoding::Cp932,
            &[0x82, 0xA0, 0x87, 0x40, 0x00, 0x00, 0x00, 0x00],
            "あ①",
            &[0x82, 0xA0, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        (
            "euc_jp",
            TextEncoding::EucJp,
            &[0xA4, 0xA2, 0xA4, 0xA4, 0x00, 0x00, 0x00, 0x00],
            "あい",
            &[0xA4, 0xA2, 0xFF, 0xA4, 0xA4, 0x00, 0x00, 0x00],
        ),
    ];

    for (label, encoding, valid_bytes, expected_text, corrupt_bytes) in cases {
        let schema = SchemaDoc::new(
            format!("cjk_{label}"),
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![FieldSpec::new(
                    "text",
                    0,
                    FieldType::FixedString {
                        len: 8,
                        encoding: encoding.clone(),
                        pad: 0,
                        trim: true,
                        on_error: TextErrorPolicy::Replace,
                    },
                )],
            },
        );

        let dec = formatkit_schema::decode(&schema, valid_bytes, &hooks).unwrap();
        assert_eq!(dec.value.as_object().unwrap()["text"].as_str(), Some(*expected_text));

        // Patching with the decoded string reproduces the exact bytes.
        let patched = formatkit_schema::patch(
            &schema,
            &[0u8; 8],
            &[FieldEdit::new(
                "text",
                SchemaValue::String((*expected_text).to_owned()),
            )],
            &hooks,
        )
        .unwrap();
        assert_eq!(patched.as_slice(), *valid_bytes);

        // Invalid byte sequences decode cleanly with U+FFFD replacement instead of erroring.
        let lossy = formatkit_schema::decode(&schema, corrupt_bytes, &hooks).unwrap();
        let text = lossy.value.as_object().unwrap()["text"].as_str().unwrap();
        assert!(text.contains('\u{FFFD}'), "{label} expected U+FFFD in `{text}`");
    }

    // 2. Verify all 15 bundled Tier 3 CJK definitions and their exact encoding distribution.
    let mut sjis_count = 0usize;
    let mut cp932_count = 0usize;
    let mut euc_count = 0usize;
    for fmt in ws_saves::formats().unwrap() {
        if fmt.migration_tier() != MigrationTier::Tier3CjkText {
            continue;
        }
        match detect_cjk_encoding(fmt) {
            Some(TextEncoding::ShiftJis) => sjis_count += 1,
            Some(TextEncoding::Cp932) => cp932_count += 1,
            Some(TextEncoding::EucJp) => euc_count += 1,
            other => panic!("unexpected CJK encoding for Tier 3 {}: {other:?}", fmt.id),
        }
    }
    assert_eq!(sjis_count, 10);
    assert_eq!(cp932_count, 4);
    assert_eq!(euc_count, 1);
    assert_eq!(sjis_count + cp932_count + euc_count, 15);
}

#[test]
fn phase2_tier1_to_tier3_full_differential_parity() {
    let hooks = WsSaveHooks::new();
    let mut tier1_count = 0usize;
    let mut tier2_count = 0usize;
    let mut tier3_count = 0usize;
    let mut checksum_resign_checked = 0usize;
    let mut copy_group_synced = 0usize;
    let mut set_field_checked = 0usize;
    let mut records_checked = 0usize;

    for fmt in ws_saves::formats().unwrap() {
        let tier = migration_tier(fmt);
        assert_eq!(tier, fmt.migration_tier());
        assert_eq!(tier.is_phase2_migrated(), fmt.is_schema_migrated());
        match tier {
            MigrationTier::Tier1ChecksumBound => tier1_count += 1,
            MigrationTier::Tier2CopyGroup => tier2_count += 1,
            MigrationTier::Tier3CjkText => tier3_count += 1,
            MigrationTier::Legacy => continue,
        }

        let size = primary_size(fmt);
        let mut buf: Vec<u8> = (0..size)
            .map(|i| {
                let hi = ((i / 10) % 10) as u8;
                let lo = (i % 10) as u8;
                (hi << 4) | lo
            })
            .collect();

        let schema = fmt.schema_doc_for_len(size).unwrap();
        let BodySpec::SparseFields { fields } = &schema.body else {
            panic!("expected SparseFields for {}", fmt.id);
        };
        let included_names: std::collections::HashSet<&str> =
            fields.iter().map(|f| f.name.as_str()).collect();

        // Populate constrained fields with valid values.
        for (idx, field) in fmt.fields.iter().enumerate() {
            let name = schema_field_name(fmt, idx).unwrap();
            if !included_names.contains(name.as_str()) {
                continue;
            }
            if let Some(constraint) = fmt.definition()["fields"][idx].get("constraint") {
                match constraint["kind"].as_str() {
                    Some("unsigned-range") => {
                        let min = constraint["minimum"].as_u64().unwrap();
                        field.write(&mut buf, &json!(min)).unwrap();
                    }
                    Some("enum") => {
                        let first = constraint["values"][0].as_u64().unwrap();
                        field.write(&mut buf, &json!(first)).unwrap();
                    }
                    Some("packed-bcd") => {
                        let min = constraint["minimum"].as_u64().unwrap();
                        let endian = if constraint["byte_order"].as_str() == Some("big") {
                            Endian::Big
                        } else {
                            Endian::Little
                        };
                        let mut bcd = vec![0u8; field.size];
                        formatkit_layout::encode_packed_bcd(min, &mut bcd, endian).unwrap();
                        let arr = Json::Array(bcd.into_iter().map(|b| json!(b)).collect());
                        field.write(&mut buf, &arr).unwrap();
                    }
                    _ => {}
                }
            }
        }

        // 1. Decode & verify via schema path.
        let decoded = fmt.decode_schema(&buf).unwrap();
        let report = fmt.verify_schema(&buf).unwrap();
        assert!(report.ok, "verify_schema failed for {}: {:?}", fmt.id, report.issues);
        assert_eq!(decoded.value.as_object().unwrap().len(), fields.len());

        // 2. Differential `set_field` parity (schema path vs legacy Field::write).
        if let Some((idx, field)) = fmt.fields.iter().enumerate().find(|(idx, f)| {
            let name = schema_field_name(fmt, *idx).unwrap();
            included_names.contains(name.as_str())
                && matches!((f.size, f.encoding.as_str()), (1, "u8") | (2, "u16le") | (4, "u32le"))
                && fmt.definition()["fields"][*idx].get("constraint").is_none()
        }) {
            let edit_val = match field.size {
                1 => json!(0x5Au64),
                2 => json!(0x5A3Cu64),
                4 => json!(0x1234_5678u64),
                _ => unreachable!(),
            };
            let mut via_schema = buf.clone();
            fmt.set_field(&mut via_schema, idx, &edit_val).unwrap();
            let mut via_legacy = buf.clone();
            fmt.validate_field_value(idx, &edit_val).unwrap();
            field.write(&mut via_legacy, &edit_val).unwrap();
            assert_eq!(via_schema, via_legacy, "set_field bit mismatch on {}", fmt.id);
            set_field_checked += 1;
        }

        // 3. CopyGroup mirror sync parity (Tier 2 + copy-group-bearing Tier 3).
        if let Some(group) = fmt.copy_groups().iter().find(|g| {
            g.fields.len() >= 2
                && g.fields.iter().all(|&fi| {
                    let name = schema_field_name(fmt, fi).unwrap();
                    included_names.contains(name.as_str())
                })
        }) {
            let primary_idx = group.fields[0];
            let primary_field = &fmt.fields[primary_idx];
            let primary_name = schema_field_name(fmt, primary_idx).unwrap();
            let format_cjk = detect_cjk_encoding(fmt);
            let is_cjk = cjk_field_encoding(primary_field, format_cjk.as_ref()).is_some();

            // Pick a clean non-constrained mirror field when possible.
            if fmt.definition()["fields"][primary_idx]
                .get("constraint")
                .is_none()
            {
                let (schema_val, legacy_json) = if is_cjk {
                    let mut raw = vec![0u8; primary_field.size];
                    let sample = b"AB";
                    let n = sample.len().min(raw.len());
                    raw[..n].copy_from_slice(&sample[..n]);
                    let s = std::str::from_utf8(&raw[..n]).unwrap().to_owned();
                    (
                        SchemaValue::String(s),
                        Json::Array(raw.into_iter().map(|b| json!(b)).collect()),
                    )
                } else {
                    match (primary_field.size, primary_field.encoding.as_str()) {
                        (1, "u8") => (SchemaValue::UInt(0x7E), json!(0x7Eu64)),
                        (2, "u16le") => (SchemaValue::UInt(0x4321), json!(0x4321u64)),
                        (4, "u32le") => (SchemaValue::UInt(0xCAFE_BABE), json!(0xCAFE_BABEu64)),
                        _ => {
                            let raw: Vec<u8> = (0..primary_field.size)
                                .map(|i| ((i * 7 + 3) & 0x7F) as u8)
                                .collect();
                            let arr = Json::Array(raw.iter().map(|&b| json!(b)).collect());
                            (SchemaValue::Bytes(raw), arr)
                        }
                    }
                };

                let patched = fmt
                    .patch_schema(&buf, &[FieldEdit::new(primary_name, schema_val)])
                    .unwrap();

                let mut expected = buf.clone();
                for &fi in &group.fields {
                    fmt.fields[fi].write(&mut expected, &legacy_json).unwrap();
                }
                assert_eq!(
                    patched, expected,
                    "CopyGroup mirror sync mismatch on {} group `{}`",
                    fmt.id, group.name
                );
                copy_group_synced += 1;
            }
        }

        // 4. Checksum verification, corruption detection, and re-sign parity for all bindings.
        if let Some(raw_checksums) = fmt.definition()["checksums"].as_object() {
            for (ck_name, binding) in raw_checksums {
                let spec = checksum_spec_from_binding(
                    ck_name,
                    binding,
                    vec![ByteRange::new(0, 64)],
                    64,
                    false,
                )
                .unwrap();
                let mut ck_schema = SchemaDoc::new(
                    format!("{}::{ck_name}", fmt.id),
                    Endian::Little,
                    BodySpec::SparseFields {
                        fields: vec![FieldSpec::new("b0", 0, FieldType::U8)],
                    },
                );
                ck_schema.checksums.push(spec);

                let mut test_buf = vec![0u8; 68];
                test_buf[..64].copy_from_slice(&buf[..64.min(buf.len())]);
                let signed = formatkit_schema::patch(
                    &ck_schema,
                    &test_buf,
                    &[FieldEdit::new("b0", SchemaValue::UInt(0x33))],
                    &hooks,
                )
                .unwrap();
                assert!(formatkit_schema::verify(&ck_schema, &signed, &hooks).ok);

                // Corrupt one byte -> verify detects corruption.
                let mut corrupt = signed.clone();
                corrupt[11] ^= 0xFF;
                assert!(!formatkit_schema::verify(&ck_schema, &corrupt, &hooks).ok);

                // Re-sign via patch -> verify passes again.
                let resigned = formatkit_schema::patch(&ck_schema, &corrupt, &[], &hooks).unwrap();
                assert!(formatkit_schema::verify(&ck_schema, &resigned, &hooks).ok);
                checksum_resign_checked += 1;
            }
        }

        // 5. RuntimeFixedRecords parity via Format::record (replaces generated/records.rs).
        for (rec_name, width) in &fmt.records {
            let start = 8usize;
            let rec_buf: Vec<u8> = (0..start + width * 2)
                .map(|i| ((i * 19 + 1) & 0xFF) as u8)
                .collect();
            let r0 = fmt.record(&rec_buf, rec_name, start, 0).unwrap();
            let r1 = fmt.record(&rec_buf, rec_name, start, 1).unwrap();
            assert_eq!(r0, &rec_buf[start..start + width]);
            assert_eq!(r1, &rec_buf[start + width..start + 2 * width]);
            assert!(fmt.record(&rec_buf, rec_name, start, 2).is_err());
            records_checked += 1;
        }
    }

    assert_eq!(tier1_count, 25, "expected 25 Tier 1 definitions");
    assert_eq!(tier2_count, 11, "expected 11 Tier 2 definitions");
    assert_eq!(tier3_count, 15, "expected 15 Tier 3 definitions");
    assert_eq!(tier1_count + tier2_count + tier3_count, 51);
    assert!(checksum_resign_checked >= 35);
    assert!(copy_group_synced >= 10);
    assert!(set_field_checked >= 45);
    assert!(records_checked >= 40);
}
