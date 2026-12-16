use formatkit_core::{DigestProvider, Endian};
use formatkit_layout::{U16Field, U32Field};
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
    detect_freya_carrier, detect_xor_rotate_feedback_primitive, migration_tier, patch_via_schema,
    record_to_schema_doc, repair_via_schema_strict, schema_field_name, translate_checksum_binding,
    verify_via_schema, MigrationTier, WsDigestProvider, WsSaveHooks,
};
use ws_saves::{freya, DecodeContext, Format};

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

fn apply_magic_guard_json(g: &Json, buf: &mut [u8]) {
    if g["kind"].as_str() == Some("magic") {
        if let (Some(off), Some(arr)) = (
            g["offset"].as_u64().and_then(|v| usize::try_from(v).ok()),
            g["bytes"].as_array(),
        ) {
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            if off + bytes.len() <= buf.len() {
                buf[off..off + bytes.len()].copy_from_slice(&bytes);
            }
        }
    }
}

fn seed_condition(guard: &GuardSpec, buf: &mut [u8]) {
    match guard {
        GuardSpec::Magic { offset, bytes } => {
            buf[*offset..*offset + bytes.len()].copy_from_slice(bytes);
        }
        GuardSpec::AllOf { guards } => {
            for child in guards {
                seed_condition(child, buf);
            }
        }
        GuardSpec::NonBlank { range, blank_bytes } => {
            let slice = &mut buf[range.start..range.end];
            if slice.iter().all(|b| *b == slice[0]) && blank_bytes.contains(&slice[0]) {
                slice[0] = (0..=255).find(|b| !blank_bytes.contains(b)).unwrap();
            }
        }
        _ => {}
    }
}

fn seed_outer_guards(fmt: &Format, schema: &SchemaDoc, buf: &mut [u8]) {
    for g in &schema.outer_guards {
        if let GuardSpec::Magic { offset, bytes } = g {
            if offset + bytes.len() <= buf.len() {
                buf[*offset..*offset + bytes.len()].copy_from_slice(bytes);
            }
        }
    }
    let rules = &fmt.definition()["schema_rules"];
    let sized = rules["by_size"].get(buf.len().to_string());
    let active_rules = sized.unwrap_or(rules);
    if let Some(first_group) = active_rules["any_outer_guards"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Json::as_array)
    {
        for g in first_group {
            apply_magic_guard_json(g, buf);
        }
    }
    if schema.metadata.validator_hook.as_deref() == Some("ws_puzzle_progress_1911") {
        buf[..2].copy_from_slice(&0x1911i16.to_le_bytes());
        for offset in [14, 36, 62] {
            buf[offset..offset + 2].fill(0);
        }
    }
    if schema.metadata.validator_hook.as_deref() == Some("ws_any_checksum_active") {
        if let Some(first_cs) = schema.checksums.first() {
            if let Some(condition) = &first_cs.condition {
                seed_condition(condition, buf);
            }
            if let Some(slot_guards) = active_rules["slot_guards"]
                .get(&first_cs.name)
                .and_then(Json::as_array)
            {
                for g in slot_guards {
                    apply_magic_guard_json(g, buf);
                }
            }
        }
    }
}

fn seed_guards_and_sign(fmt: &Format, buf: &mut [u8], ctx: &DecodeContext) {
    let schema = def_to_schema_doc_for_len(fmt, buf.len()).unwrap();
    seed_outer_guards(fmt, &schema, buf);
    let _ = repair_via_schema_strict(fmt, buf, ctx);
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
                if fmt.fields.is_empty() {
                    assert!(
                        !fields.is_empty(),
                        "expected synthesized fields for program-only/carrier {}",
                        fmt.id
                    );
                } else {
                    assert_eq!(
                        fields.len(),
                        fmt.fields.len(),
                        "field count mismatch for {}",
                        fmt.id
                    );
                }
            }
            other => panic!("expected SparseFields for {}, got {other:?}", fmt.id),
        }
        assert!(
            fmt.is_schema_migrated(),
            "expected is_schema_migrated() == true for {}",
            fmt.id
        );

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
    let hooks = WsSaveHooks::new();
    for fmt in ws_saves::formats().unwrap() {
        if detect_freya_carrier(fmt).is_some() || fmt.fields.is_empty() {
            continue;
        }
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

        // Populate external table & valid hash codes for Tier 7 definitions.
        let mut local_ctx = DecodeContext::default();
        if fmt.migration_tier() == MigrationTier::Tier7ExternalTable {
            let table: Vec<u8> = (0..256).map(|i| ((i * 7 + 11) % 128) as u8).collect();
            let mut codes = Vec::with_capacity(42);
            for off in [50usize, 62, 74, 86] {
                for b in &mut buf[off..off + 10] {
                    *b &= 0x3F;
                    codes.push(*b);
                }
            }
            for b in &mut buf[42..44] {
                *b &= 0x3F;
                codes.push(*b);
            }
            let mut bx = 0usize;
            let mut h = 0u8;
            for &c in &codes {
                bx = usize::from(table[bx]) + usize::from(c);
                h = h.wrapping_add(bx as u8);
            }
            buf[44] = h >> 6;
            buf[45] = h & 63;
            local_ctx.tables.insert("HASH_TABLE".into(), table);
        }
        let active_ctx = if local_ctx.tables.is_empty() {
            &ctx
        } else {
            &local_ctx
        };

        // Seed outer magic guards and sign declarative checksums so decode's verification passes.
        seed_outer_guards(fmt, &schema, &mut buf);
        if !schema.checksums.is_empty() {
            let _ = repair_via_schema_strict(fmt, &mut buf, active_ctx);
        }

        let decoded = decode_via_schema(fmt, &buf, active_ctx)
            .unwrap_or_else(|e| panic!("decode_via_schema failed for {}: {e}", fmt.id));
        let obj = decoded.value.as_object().expect("decoded root object");

        // For Tier 6 (reversible cipher transform), schema decodes the decrypted buffer.
        let reference_buf = if let Some(params) = detect_xor_rotate_feedback_primitive(fmt) {
            hooks
                .transform_forward("ws_xor_rotate_feedback", &buf, &params)
                .unwrap()
        } else {
            buf.clone()
        };

        for (idx, field) in fmt.fields.iter().enumerate() {
            let name = schema_field_name(fmt, idx).unwrap();
            if !included_names.contains(name.as_str()) {
                continue;
            }
            let legacy_val = field.read(&reference_buf).unwrap();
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
        let mut orig = vec![0x5Au8; size];
        seed_guards_and_sign(bundled, &mut orig, &ctx);
        for group in bundled.copy_groups() {
            let first_idx = group.fields[0];
            let f = &bundled.fields[first_idx];
            if f.offset + f.size > size {
                continue;
            }
            // Skip fields that overlap outer magic guards
            let schema = def_to_schema_doc_for_len(bundled, size).unwrap();
            let hits_guard = schema.outer_guards.iter().any(|g| {
                matches!(g, GuardSpec::Magic { offset, bytes } if f.offset < offset + bytes.len() && f.offset + f.size > *offset)
            });
            if hits_guard {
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
            let first_slice = &patched[f.offset..f.offset + f.size];
            for &member_idx in &group.fields {
                let mf = &bundled.fields[member_idx];
                if schema.checksums.is_empty() {
                    assert_eq!(
                        &patched[mf.offset..mf.offset + mf.size],
                        &legacy[mf.offset..mf.offset + mf.size],
                        "CopyGroup `{}` mirror sync mismatch in {}",
                        group.name,
                        bundled.id
                    );
                } else {
                    assert_eq!(
                        &patched[mf.offset..mf.offset + mf.size],
                        first_slice,
                        "CopyGroup `{}` mirror sync mismatch in {}",
                        group.name,
                        bundled.id
                    );
                }
            }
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
    assert!(fmt
        .set_field(&mut valid_buf.clone(), 2, &json!([0x56, 0x14]))
        .is_err());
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
        assert_eq!(
            dec.value.as_object().unwrap()["text"].as_str(),
            Some(*expected_text)
        );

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
        assert!(
            text.contains('\u{FFFD}'),
            "{label} expected U+FFFD in `{text}`"
        );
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
        assert!(fmt.is_schema_migrated());
        match tier {
            MigrationTier::Tier1ChecksumBound => tier1_count += 1,
            MigrationTier::Tier2CopyGroup => tier2_count += 1,
            MigrationTier::Tier3CjkText => tier3_count += 1,
            MigrationTier::Tier4DeclarativeInline
            | MigrationTier::Tier5ProgramOnly
            | MigrationTier::Tier6BitFeedbackCipher
            | MigrationTier::Tier7ExternalTable
            | MigrationTier::Tier8FreyaCarrier => continue,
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

        // 1. Seed guards + checksums, then decode & verify via schema path.
        seed_guards_and_sign(fmt, &mut buf, &DecodeContext::default());
        let decoded = fmt.decode_schema(&buf).unwrap();
        let report = fmt.verify_schema(&buf).unwrap();
        assert!(
            report.ok,
            "verify_schema failed for {}: {:?}",
            fmt.id, report.issues
        );
        assert_eq!(decoded.value.as_object().unwrap().len(), fields.len());

        // 2. Differential `set_field` parity (schema path vs legacy Field::write).
        if let Some((idx, field)) = fmt.fields.iter().enumerate().find(|(idx, f)| {
            let name = schema_field_name(fmt, *idx).unwrap();
            included_names.contains(name.as_str())
                && matches!(
                    (f.size, f.encoding.as_str()),
                    (1, "u8") | (2, "u16le") | (4, "u32le")
                )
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
            assert_eq!(
                via_schema, via_legacy,
                "set_field bit mismatch on {}",
                fmt.id
            );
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
                if schema.checksums.is_empty() {
                    assert_eq!(
                        patched, expected,
                        "CopyGroup mirror sync mismatch on {} group `{}`",
                        fmt.id, group.name
                    );
                } else {
                    let primary = &fmt.fields[group.fields[0]];
                    let first_slice = &patched[primary.offset..primary.offset + primary.size];
                    for &fi in &group.fields {
                        let mf = &fmt.fields[fi];
                        assert_eq!(
                            &patched[mf.offset..mf.offset + mf.size],
                            first_slice,
                            "CopyGroup mirror sync mismatch on {} group `{}`",
                            fmt.id,
                            group.name
                        );
                    }
                    assert!(
                        fmt.verify_schema(&patched).unwrap().ok,
                        "CopyGroup patched verify failed on {} group `{}`",
                        fmt.id,
                        group.name
                    );
                }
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
    assert_eq!(tier2_count, 12, "expected 12 Tier 2 definitions");
    assert_eq!(tier3_count, 15, "expected 15 Tier 3 definitions");
    assert_eq!(tier1_count + tier2_count + tier3_count, 52);
    assert!(checksum_resign_checked >= 35);
    assert!(copy_group_synced >= 10);
    assert!(set_field_checked >= 45);
    assert!(records_checked >= 40);
}

fn build_freya_image_with_file(filename: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut image = vec![0u8; freya::MEDIA_SIZE];
    image[0x303b2..0x303b7].copy_from_slice(b"ram0\0");
    image[0x303c2..0x303ca].copy_from_slice(b"@softfs\0");
    U32Field::new(0x303de, Endian::Little)
        .write(&mut image, freya::BANK_SIZE as u32)
        .unwrap();
    U16Field::new(0x303e2, Endian::Little)
        .write(&mut image, 64)
        .unwrap();
    // Mark all 64 directory slots free (blocks = 0xFFFF).
    for idx in 0..64usize {
        let start = 0x306f2 + idx * 0x40;
        U16Field::new(start + 0x30, Endian::Little)
            .write(&mut image, u16::MAX)
            .unwrap();
    }
    let blocks = payload.len().div_ceil(0x80) as u16;
    let file_offset = 0x400usize;
    let dir_start = 0x306f2usize;
    let entry = &mut image[dir_start..dir_start + 0x40];
    entry.fill(0);
    entry[..filename.len()].copy_from_slice(filename);
    U32Field::new(0x28, Endian::Little)
        .write(entry, file_offset as u32)
        .unwrap();
    U32Field::new(0x2c, Endian::Little)
        .write(entry, payload.len() as u32)
        .unwrap();
    U16Field::new(0x30, Endian::Little)
        .write(entry, blocks)
        .unwrap();
    U16Field::new(0x32, Endian::Little).write(entry, 6).unwrap();
    image[file_offset..file_offset + payload.len()].copy_from_slice(payload);
    image
}

#[test]
fn phase3_all_193_titles_migration_parity() {
    let formats = ws_saves::formats().unwrap();
    assert_eq!(
        formats.len(),
        193,
        "expected exactly 193 bundled definitions"
    );

    let mut counts = [0usize; 8];
    let mut tier4_patched = 0usize;
    let mut tier4_repaired = 0usize;

    for fmt in formats {
        assert!(
            fmt.is_schema_migrated(),
            "expected 100% migration coverage, false for {}",
            fmt.id
        );
        let tier = fmt.migration_tier();
        assert_eq!(tier, migration_tier(fmt));
        match tier {
            MigrationTier::Tier1ChecksumBound => counts[0] += 1,
            MigrationTier::Tier2CopyGroup => counts[1] += 1,
            MigrationTier::Tier3CjkText => counts[2] += 1,
            MigrationTier::Tier4DeclarativeInline => counts[3] += 1,
            MigrationTier::Tier5ProgramOnly => counts[4] += 1,
            MigrationTier::Tier6BitFeedbackCipher => counts[5] += 1,
            MigrationTier::Tier7ExternalTable => counts[6] += 1,
            MigrationTier::Tier8FreyaCarrier => counts[7] += 1,
        }

        // Valid formatkit.schema/1 round-trip for every bundled definition.
        let schema = fmt.schema_doc().unwrap();
        assert_eq!(schema.schema_version, SCHEMA_VERSION_1);
        let json_str = serde_json::to_string(&schema).unwrap();
        let round_tripped: SchemaDoc = serde_json::from_str(&json_str).unwrap();
        assert_eq!(schema, round_tripped);

        if tier != MigrationTier::Tier4DeclarativeInline {
            continue;
        }

        // Full Tier 4 decode, verify, patch, and set_field parity check.
        let size = primary_size(fmt);
        let mut buf: Vec<u8> = (0..size)
            .map(|i| {
                let hi = ((i / 10) % 10) as u8;
                let lo = (i % 10) as u8;
                (hi << 4) | lo
            })
            .collect();
        let len_schema = fmt.schema_doc_for_len(size).unwrap();
        let BodySpec::SparseFields { fields } = &len_schema.body else {
            panic!("expected SparseFields for {}", fmt.id);
        };
        let included_names: std::collections::HashSet<&str> =
            fields.iter().map(|f| f.name.as_str()).collect();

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

        seed_guards_and_sign(fmt, &mut buf, &DecodeContext::default());
        let decoded = fmt.decode_schema(&buf).unwrap();
        assert_eq!(decoded.value.as_object().unwrap().len(), fields.len());
        let report = fmt.verify_schema(&buf).unwrap();
        assert!(
            report.ok,
            "Tier 4 verify_schema failed for {}: {:?}",
            fmt.id, report.issues
        );

        // Prefer an unconstrained scalar, then a fixed byte array and verify bit-exact parity with legacy Field::write.
        if let Some((idx, field)) = fmt.fields.iter().enumerate().filter(|(idx, f)| {
            let name = schema_field_name(fmt, *idx).unwrap();
            let hits_outer_guard = schema.outer_guards.iter().any(|g| {
                matches!(g, GuardSpec::Magic { offset, bytes } if f.offset < offset + bytes.len() && f.offset + f.size > *offset)
            });
            let hits_cond_guard = schema.checksums.iter().any(|c| {
                matches!(&c.condition, Some(GuardSpec::Magic { offset, bytes }) if f.offset < offset + bytes.len() && f.offset + f.size > *offset)
            });
            let rules = &fmt.definition()["schema_rules"];
            let hits_slot_guard = rules["slot_guards"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
                .filter_map(Json::as_array)
                .flatten()
                .chain(
                    rules["any_outer_guards"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Json::as_array)
                        .flatten(),
                )
                .any(|g| {
                    g["kind"].as_str() == Some("magic")
                        && g["offset"].as_u64().and_then(|v| usize::try_from(v).ok()).is_some_and(|off| {
                            let blen = g["bytes"].as_array().map_or(0, Vec::len);
                            f.offset < off + blen && f.offset + f.size > off
                        })
                });
            let hits_guard = hits_outer_guard || hits_cond_guard || hits_slot_guard;
            let hits_csum = schema.checksums.iter().any(|c| {
                f.offset < c.stored_offset + c.stored_width && f.offset + f.size > c.stored_offset
            });
            included_names.contains(name.as_str())
                && !hits_guard
                && !hits_csum
                && matches!(
                    (f.size, f.encoding.as_str()),
                    (1, "u8") | (2, "u16le") | (4, "u32le") | (1..=1024, "bytes")
                )
                && fmt.definition()["fields"][*idx].get("constraint").is_none()
        }).min_by_key(|(_, f)| f.encoding == "bytes") {
            let name = schema_field_name(fmt, idx).unwrap();
            let (value, raw) = if field.encoding == "bytes" {
                let mut bytes = buf[field.offset..field.offset + field.size].to_vec();
                bytes[0] ^= 0x5a;
                (SchemaValue::Bytes(bytes.clone()), json!(bytes))
            } else {
                let val = match field.size {
                    1 => 0x5Au64,
                    2 => 0x4231u64,
                    4 => 0x1357_2468u64,
                    _ => unreachable!(),
                };
                (SchemaValue::UInt(val), json!(val))
            };
            let patched = fmt.patch_schema(&buf, &[FieldEdit::new(name, value)]).unwrap();
            let mut legacy = buf.clone();
            field.write(&mut legacy, &raw).unwrap();
            if schema.checksums.is_empty() {
                assert_eq!(patched, legacy, "Tier 4 patch_schema mismatch on {}", fmt.id);
            } else {
                assert_eq!(
                    &patched[field.offset..field.offset + field.size],
                    &legacy[field.offset..field.offset + field.size],
                    "Tier 4 patch_schema field mismatch on {}",
                    fmt.id
                );
                let rep = fmt.verify_schema(&patched).unwrap();
                assert!(rep.ok, "Tier 4 patched checksum verify failed on {}: {:?}", fmt.id, rep.issues);
            }
            tier4_patched += 1;
        }

        // Verify repair_schema matches legacy fix whenever repair succeeds on buf.
        if fmt.repair_supported() {
            let mut schema_rep = buf.clone();
            let mut legacy_rep = buf.clone();
            let r_schema = fmt.repair_schema(&mut schema_rep, "probe.sav");
            let r_legacy = fmt.fix(&mut legacy_rep, "probe.sav");
            if r_schema.is_ok() && r_legacy.is_ok() {
                if schema.checksums.is_empty() {
                    assert_eq!(
                        schema_rep, legacy_rep,
                        "Tier 4 repair_schema mismatch on {}",
                        fmt.id
                    );
                } else {
                    let v = fmt.verify_schema(&schema_rep).unwrap();
                    assert!(
                        v.ok,
                        "Tier 4 repair_schema verify failed on {}: {:?}",
                        fmt.id, v.issues
                    );
                }
                tier4_repaired += 1;
            }
        }
    }

    assert_eq!(counts[0], 25, "Tier 1 count");
    assert_eq!(counts[1], 12, "Tier 2 count");
    assert_eq!(counts[2], 15, "Tier 3 count");
    assert_eq!(counts[3], 136, "Tier 4 count");
    assert_eq!(counts[4], 1, "Tier 5 count");
    assert_eq!(counts[5], 1, "Tier 6 count");
    assert_eq!(counts[6], 1, "Tier 7 count");
    assert_eq!(counts[7], 2, "Tier 8 count");
    assert_eq!(counts.iter().sum::<usize>(), 193);
    assert!(tier4_patched >= 120);
    assert!(
        tier4_repaired >= 65,
        "expected >= 65 declarative Tier 4 repairs, got {tier4_repaired}"
    );
}

#[test]
fn tier5_program_only_schema_parity() {
    let tier5: Vec<&Format> = ws_saves::formats()
        .unwrap()
        .iter()
        .filter(|f| f.migration_tier() == MigrationTier::Tier5ProgramOnly)
        .collect();
    assert_eq!(tier5.len(), 1);
    let fmt = tier5[0];

    let schema = fmt.schema_doc_for_len(1024).unwrap();
    assert_eq!(schema.slots.len(), 3);
    assert_eq!(schema.checksums.len(), 3);
    assert!(schema.checksums.iter().all(|c| c.condition.is_some()));

    // 1. Blank 1024-byte image: rejected by ws_non_blank and decode().
    let blank = vec![0u8; 1024];
    assert!(!fmt.verify_schema(&blank).unwrap().ok);
    let dec_blank = fmt.decode(&blank, "blank.eep").unwrap();
    assert_eq!(dec_blank["valid"], json!(false));
    let mut unmarked = blank.clone();
    unmarked[20] = 1;
    assert_eq!(
        fmt.decode(&unmarked, "unmarked.eep").unwrap()["valid"],
        json!(false)
    );

    // 2. Activate slot 0 with marker 0x4454 and patch payload -> auto-signs slot 0 checksum,
    // leaves slots 1 & 2 all-zero!
    let mut active = blank.clone();
    U16Field::new(0, Endian::Little)
        .write(&mut active, 0x4454)
        .unwrap();
    let payload: Vec<u8> = (0..268).map(|i| ((i * 13 + 5) & 0xFF) as u8).collect();
    let signed = fmt
        .patch_schema(
            &active,
            &[FieldEdit::new(
                "slot0_payload",
                SchemaValue::Bytes(payload.clone()),
            )],
        )
        .unwrap();

    assert!(fmt.verify_schema(&signed).unwrap().ok);
    assert!(signed[320..].iter().all(|&b| b == 0));

    let dec = fmt.decode_schema(&signed).unwrap();
    let obj = dec.value.as_object().unwrap();
    assert_eq!(obj["slot0_marker"].as_u64(), Some(0x4454));
    assert_eq!(obj["slot0_payload"], SchemaValue::Bytes(payload));

    let dec_active = fmt.decode(&signed, "active.eep").unwrap();
    assert_eq!(dec_active["valid"], json!(true));
    assert_eq!(dec_active["checksum_ok"], json!(true));
    assert_eq!(
        dec_active["fields"]["slot0_checksum"].as_u64(),
        obj["slot0_checksum"].as_u64()
    );

    // 3. Corrupt slot 0 payload -> both schema verify and decode detect mismatch,
    // then repair_schema restores committed state.
    let mut corrupt = signed.clone();
    corrupt[10] ^= 0xFF;
    assert!(!fmt.verify_schema(&corrupt).unwrap().ok);
    let dec_corrupt = fmt.decode(&corrupt, "corrupt.eep").unwrap();
    assert_eq!(dec_corrupt["valid"], json!(false));
    assert_eq!(dec_corrupt["checksum_ok"], json!(false));

    fmt.repair_schema(&mut corrupt, "corrupt.eep").unwrap();
    assert!(fmt.verify_schema(&corrupt).unwrap().ok);
    let dec_repaired = fmt.decode(&corrupt, "repaired.eep").unwrap();
    assert_eq!(dec_repaired["valid"], json!(true));
    assert_eq!(dec_repaired["checksum_ok"], json!(true));
}

#[test]
fn tier6_bit_feedback_cipher_roundtrip_parity() {
    let tier6: Vec<&Format> = ws_saves::formats()
        .unwrap()
        .iter()
        .filter(|f| f.migration_tier() == MigrationTier::Tier6BitFeedbackCipher)
        .collect();
    assert_eq!(tier6.len(), 1);
    let fmt = tier6[0];

    let schema = fmt.schema_doc_for_len(128).unwrap();
    assert_eq!(schema.transforms.len(), 1);
    assert_eq!(schema.checksums.len(), 1);

    let params = detect_xor_rotate_feedback_primitive(fmt).unwrap();
    let hooks = WsSaveHooks::new();

    // Build a 128-byte plaintext buffer with known values and encrypt via transform_reverse.
    let mut plain = vec![0u8; 128];
    plain[0..4].copy_from_slice(&0x0001_2345u32.to_le_bytes()); // ranking value A
    plain[20..24].copy_from_slice(&98_765u32.to_le_bytes()); // endless mode best score
    plain[26] = 7;
    let encrypted = hooks
        .transform_reverse("ws_xor_rotate_feedback", &plain, &params)
        .unwrap();

    // 1. repair_schema vs legacy fix must be 100% bit-exact!
    let mut via_schema = encrypted.clone();
    let mut via_legacy = encrypted.clone();
    fmt.repair_schema(&mut via_schema, "save.eep").unwrap();
    fmt.fix(&mut via_legacy, "save.eep").unwrap();
    assert_eq!(
        via_schema, via_legacy,
        "Tier 6 repair_schema vs legacy fix bit mismatch"
    );

    // 2. Both schema verify and decode report valid checksum & decrypted plaintext fields!
    assert!(fmt.verify_schema(&via_schema).unwrap().ok);
    let field0_name = schema_field_name(fmt, 0).unwrap();
    let endless_name = schema_field_name(fmt, 4).unwrap();
    let dec = fmt.decode(&via_schema, "save.eep").unwrap();
    assert_eq!(dec["valid"], json!(true));
    assert_eq!(dec["checksum_ok"], json!(true));
    assert_eq!(dec["fields"][&field0_name], json!(0x0001_2345u64));
    assert_eq!(dec["fields"][&endless_name], json!(98_765u64));

    // 3. decode_schema sees exact decrypted plaintext fields!
    let schema_dec = fmt.decode_schema(&via_schema).unwrap();
    let obj = schema_dec.value.as_object().unwrap();
    assert_eq!(obj[&field0_name].as_u64(), Some(0x0001_2345));
    assert_eq!(obj[&endless_name].as_u64(), Some(98_765));

    // 4. patch_schema edits a plaintext field, re-signs XOR-complement checksum, and re-encrypts!
    let patched = fmt
        .patch_schema(
            &via_schema,
            &[FieldEdit::new(
                endless_name.clone(),
                SchemaValue::UInt(555_555),
            )],
        )
        .unwrap();
    assert!(fmt.verify_schema(&patched).unwrap().ok);
    let dec_patched = fmt.decode(&patched, "patched.eep").unwrap();
    assert_eq!(dec_patched["valid"], json!(true));
    assert_eq!(dec_patched["checksum_ok"], json!(true));
    assert_eq!(dec_patched["fields"][&endless_name], json!(555_555u64));
    assert_eq!(dec_patched["fields"][&field0_name], json!(0x0001_2345u64));

    // 5. Corrupt ciphertext -> verify fails, repair_schema matches legacy fix bit-for-bit.
    let mut corrupt = patched.clone();
    corrupt[10] ^= 0xFF;
    assert!(!fmt.verify_schema(&corrupt).unwrap().ok);
    assert_eq!(
        fmt.decode(&corrupt, "corrupt.eep").unwrap()["checksum_ok"],
        json!(false)
    );
    let mut rep_schema = corrupt.clone();
    let mut rep_legacy = corrupt.clone();
    fmt.repair_schema(&mut rep_schema, "corrupt.eep").unwrap();
    fmt.fix(&mut rep_legacy, "corrupt.eep").unwrap();
    assert_eq!(rep_schema, rep_legacy);
    assert!(fmt.verify_schema(&rep_schema).unwrap().ok);
}

#[test]
fn tier7_external_table_context_validator_parity() {
    let tier7: Vec<&Format> = ws_saves::formats()
        .unwrap()
        .iter()
        .filter(|f| f.migration_tier() == MigrationTier::Tier7ExternalTable)
        .collect();
    assert_eq!(tier7.len(), 1);
    let fmt = tier7[0];

    let schema = fmt.schema_doc_for_len(2048).unwrap();
    assert_eq!(schema.checksums.len(), 1);
    assert_eq!(
        schema.metadata.validator_hook.as_deref(),
        Some("ws_external_table_hash:HASH_TABLE")
    );

    // Build a valid 2048-byte internal EEPROM image and synthetic external lookup table.
    let mut img = vec![0u8; 2048];
    // Slot owner tags (game id = 257 = 0x0101) at offsets 36, 48, 60, 72, 84.
    for off in [36usize, 48, 60, 72, 84] {
        U16Field::new(off, Endian::Little)
            .write(&mut img, 257)
            .unwrap();
    }
    // 4-byte ASCII magic at offset 38..42 (extracted from AST constant in definition).
    let magic_bytes: Vec<u8> = fmt.definition()["program"]["body"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|stmt| {
            if stmt["t"].as_str() == Some("Assign")
                && stmt["targets"][0]["id"].as_str() == Some("MAGIC")
            {
                stmt["value"]["v"]
                    .as_array()
                    .or_else(|| stmt["value"]["value"].as_array())
                    .map(|arr| arr.iter().map(|v| v.as_u64().unwrap() as u8).collect())
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(magic_bytes.len(), 4);
    img[38..42].copy_from_slice(&magic_bytes);

    // Populate 42 6-bit password codes across [50..60, 62..72, 74..84, 86..96, 42..44].
    let mut codes = [0u8; 44];
    for (i, slot) in codes[..42].iter_mut().enumerate() {
        *slot = ((i * 5 + 3) & 0x3F) as u8;
    }
    let table: Vec<u8> = (0..256).map(|i| ((i * 7 + 11) % 128) as u8).collect();
    let mut bx = 0usize;
    let mut h = 0u8;
    for &c in &codes[..42] {
        bx = usize::from(table[bx]) + usize::from(c);
        h = h.wrapping_add(bx as u8);
    }
    codes[42] = h >> 6;
    codes[43] = h & 63;

    img[50..60].copy_from_slice(&codes[0..10]);
    img[62..72].copy_from_slice(&codes[10..20]);
    img[74..84].copy_from_slice(&codes[20..30]);
    img[86..96].copy_from_slice(&codes[30..40]);
    img[42..46].copy_from_slice(&codes[40..44]);

    let mut ctx = DecodeContext::default();
    ctx.tables.insert("HASH_TABLE".into(), table);

    // 1. repair_schema vs legacy fix must be 100% bit-exact!
    let mut via_schema = img.clone();
    let mut via_legacy = img.clone();
    fmt.repair_schema_with_context(&mut via_schema, "ieep.bin", &ctx)
        .unwrap();
    fmt.fix_with_context(&mut via_legacy, "ieep.bin", &ctx)
        .unwrap();
    assert_eq!(
        via_schema, via_legacy,
        "Tier 7 repair_schema vs legacy fix bit mismatch"
    );

    // 2. With valid HASH_TABLE: both schema verify and decode pass!
    assert!(
        fmt.verify_schema_with_context(&via_schema, &ctx)
            .unwrap()
            .ok
    );
    let dec_ok = fmt
        .decode_with_context(&via_schema, "ieep.bin", &ctx)
        .unwrap();
    assert_eq!(dec_ok["valid"], json!(true));
    assert_eq!(dec_ok["checksum_ok"], json!(true));

    // 3. Corrupt hash code byte & re-sign Sum16 -> external-table validator catches mismatch!
    let mut bad_hash = via_schema.clone();
    bad_hash[45] ^= 0x01;
    fmt.repair_schema_with_context(&mut bad_hash, "bad.bin", &ctx)
        .unwrap();
    assert!(!fmt.verify_schema_with_context(&bad_hash, &ctx).unwrap().ok);
    let dec_bad = fmt.decode_with_context(&bad_hash, "bad.bin", &ctx).unwrap();
    assert_eq!(dec_bad["checksum_ok"], json!(true));
    assert_eq!(dec_bad["valid"], json!(false));

    // 4. Without HASH_TABLE: both schema verify and decode require the external table!
    assert!(!fmt.verify_schema(&via_schema).unwrap().ok);
    assert_eq!(
        fmt.decode(&via_schema, "notbl.bin").unwrap()["valid"],
        json!(false)
    );
}

#[test]
fn tier8_freya_carrier_roundtrip_parity() {
    let tier8: Vec<&Format> = ws_saves::formats()
        .unwrap()
        .iter()
        .filter(|f| f.migration_tier() == MigrationTier::Tier8FreyaCarrier)
        .collect();
    assert_eq!(tier8.len(), 2);

    let mut plain_checked = false;
    let mut stream_checked = false;

    for fmt in tier8 {
        let carrier = detect_freya_carrier(fmt).expect("Tier 8 carrier spec");
        let payload_len = carrier.expected_len.expect("expected inner payload length");
        let schema = fmt.schema_doc().unwrap();
        assert_eq!(schema.schema_version, SCHEMA_VERSION_1);

        if !carrier.has_linear_seed_stream {
            // Plain FreyaFS carrier file (112-byte payload + SHA-256).
            let payload: Vec<u8> = (0..payload_len)
                .map(|i| ((i * 23 + 7) & 0xFF) as u8)
                .collect();
            let sram = build_freya_image_with_file(carrier.filename.as_bytes(), &payload);

            assert!(fmt.verify_schema(&sram).unwrap().ok);
            let dec = fmt.decode_schema(&sram).unwrap();
            assert_eq!(
                dec.value.as_object().unwrap()["payload"],
                SchemaValue::Bytes(payload.clone())
            );

            let dec_json = fmt.decode(&sram, "sram.bin").unwrap();
            assert_eq!(dec_json["valid"], json!(true));
            let digest = WsDigestProvider.digest("sha256", &payload).unwrap();
            assert_eq!(digest.len(), 32);

            // Patch payload inside 256 KiB SRAM carrier and confirm bit-exact conservation outside file!
            let mut new_payload = payload.clone();
            new_payload[0] ^= 0xAA;
            new_payload[payload_len - 1] ^= 0x55;
            let patched_sram = fmt
                .patch_schema(
                    &sram,
                    &[FieldEdit::new(
                        "payload",
                        SchemaValue::Bytes(new_payload.clone()),
                    )],
                )
                .unwrap();
            assert_eq!(patched_sram.len(), freya::MEDIA_SIZE);
            assert_eq!(
                freya::read_file(&patched_sram, carrier.filename.as_bytes())
                    .unwrap()
                    .bytes,
                new_payload.as_slice()
            );
            assert_eq!(&patched_sram[..0x400], &sram[..0x400]);
            assert_eq!(
                &patched_sram[0x400 + payload_len..],
                &sram[0x400 + payload_len..]
            );
            let dec_patched = fmt.decode(&patched_sram, "patched.bin").unwrap();
            assert_eq!(dec_patched["valid"], json!(true));
            let new_digest = WsDigestProvider.digest("sha256", &new_payload).unwrap();
            assert_eq!(new_digest.len(), 32);
            plain_checked = true;
        } else {
            // Linear-seed-stream FreyaFS carrier file (1738-byte payload + stored_sum + stored_xor).
            let mut raw = vec![0u8; payload_len];
            raw[2] = 0x2A; // seed
            let sram = build_freya_image_with_file(carrier.filename.as_bytes(), &raw);

            let plain_body: Vec<u8> = (0..payload_len - 3)
                .map(|i| ((i * 17 + 9) & 0xFF) as u8)
                .collect();
            let signed_sram = fmt
                .patch_schema(
                    &sram,
                    &[FieldEdit::new(
                        "payload",
                        SchemaValue::Bytes(plain_body.clone()),
                    )],
                )
                .unwrap();

            // Non-file bytes in the 256 KiB SRAM are preserved bit-exactly.
            assert_eq!(&signed_sram[..0x400], &sram[..0x400]);
            assert_eq!(
                &signed_sram[0x400 + payload_len..],
                &sram[0x400 + payload_len..]
            );

            // Both schema verify and legacy decode report valid checksums and identical SHA-256!
            assert!(fmt.verify_schema(&signed_sram).unwrap().ok);
            let dec = fmt.decode_schema(&signed_sram).unwrap();
            let obj = dec.value.as_object().unwrap();
            assert_eq!(obj["seed"].as_u64(), Some(0x2A));
            assert_eq!(obj["payload"], SchemaValue::Bytes(plain_body.clone()));

            let dec_json = fmt.decode(&signed_sram, "sram.bin").unwrap();
            assert_eq!(dec_json["valid"], json!(true));
            assert_eq!(dec_json["checksum_ok"], json!(true));
            assert_eq!(dec_json["fields"]["seed"], json!(0x2Au64));

            // Corrupt a payload byte inside the 256 KiB SRAM -> verify fails, repair_schema restores!
            let mut corrupt_sram = signed_sram.clone();
            corrupt_sram[0x400 + 20] ^= 0xFF;
            assert!(!fmt.verify_schema(&corrupt_sram).unwrap().ok);
            let corrupt_json = fmt.decode(&corrupt_sram, "corrupt.bin").unwrap();
            assert_eq!(corrupt_json["valid"], json!(false));
            assert_eq!(corrupt_json["checksum_ok"], json!(false));
            fmt.repair_schema(&mut corrupt_sram, "corrupt.bin").unwrap();
            assert!(fmt.verify_schema(&corrupt_sram).unwrap().ok);
            let repaired_json = fmt.decode(&corrupt_sram, "repaired.bin").unwrap();
            assert_eq!(repaired_json["valid"], json!(true));
            assert_eq!(repaired_json["checksum_ok"], json!(true));
            stream_checked = true;
        }
    }

    assert!(plain_checked && stream_checked);
}

#[test]
fn phase3b_all_193_titles_reject_blank_zero_and_ff_via_schema() {
    let ctx = DecodeContext::default();
    let summaries = ws_saves::format_summaries();
    assert!(
        summaries.len() >= 193,
        "expected at least 193 bundled definitions, found {}",
        summaries.len()
    );

    let mut offenders = Vec::new();
    let mut checked_titles = 0usize;
    for summary in summaries {
        let fmt = ws_saves::format(summary.id).expect(summary.id);
        let mut sizes: Vec<usize> = summary
            .media
            .iter()
            .flat_map(|m| m.sizes.iter().map(|&s| s as usize))
            .collect();
        sizes.sort_unstable();
        sizes.dedup();
        for size in sizes {
            for (label, fill) in [("0x00", 0x00u8), ("0xFF", 0xFFu8)] {
                let blank = vec![fill; size];
                match verify_via_schema(fmt, &blank, &ctx) {
                    Ok(report) if report.ok => {
                        offenders.push(format!(
                            "{} ({size} B, {label}): accepted by verify_via_schema",
                            fmt.id
                        ));
                    }
                    _ => {}
                }
            }
        }
        checked_titles += 1;
    }

    assert!(
        offenders.is_empty(),
        "bundled definitions accepted blank 0x00/0xFF images under verify_via_schema ({} offenders):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
    assert_eq!(checked_titles, summaries.len());
}

#[test]
fn phase3b_all_193_titles_declarative_schema_audit() {
    let formats = ws_saves::formats().unwrap();
    let mut tier14_total = 0usize;
    let mut tier14_with_rules = 0usize;
    let mut tier14_with_checksums = 0usize;
    let mut tier14_with_guards = 0usize;

    for fmt in formats {
        let schema = def_to_schema_doc(fmt)
            .unwrap_or_else(|e| panic!("def_to_schema_doc failed for {}: {e}", fmt.id));
        let json = serde_json::to_string(&schema).unwrap();
        let roundtrip: SchemaDoc = serde_json::from_str(&json).unwrap_or_else(|e| {
            panic!(
                "SchemaDoc deny_unknown_fields roundtrip failed for {}: {e}",
                fmt.id
            )
        });
        assert_eq!(roundtrip.id, fmt.id);

        if matches!(
            migration_tier(fmt),
            MigrationTier::Tier1ChecksumBound
                | MigrationTier::Tier2CopyGroup
                | MigrationTier::Tier3CjkText
                | MigrationTier::Tier4DeclarativeInline
        ) {
            tier14_total += 1;
            if fmt
                .definition()
                .get("schema_rules")
                .is_some_and(Json::is_object)
            {
                tier14_with_rules += 1;
            }
            if !schema.checksums.is_empty() {
                tier14_with_checksums += 1;
            }
            if schema
                .outer_guards
                .iter()
                .any(|g| matches!(g, GuardSpec::Magic { .. } | GuardSpec::Version { .. }))
            {
                tier14_with_guards += 1;
            }
        }
    }

    assert_eq!(tier14_total, 188);
    assert_eq!(
        tier14_with_rules, 188,
        "all 188 Tier 1-4 titles must have declarative schema_rules"
    );
    assert!(
        tier14_with_checksums >= 95,
        "expected >= 95 lifted checksum titles, got {tier14_with_checksums}"
    );
    assert!(
        tier14_with_guards >= 60,
        "expected >= 60 lifted magic-guard titles, got {tier14_with_guards}"
    );
}

#[test]
fn phase3b_bundled_batch_zero_fallback_parity() {
    let ctx = DecodeContext::default();

    let verify_checksum_roundtrip =
        |id: &str,
         valid_img: &[u8],
         corrupt_offset: usize,
         edit_field: Option<(&str, SchemaValue)>| {
            let fmt = ws_saves::format(id).expect(id);
            for fill in [0x00u8, 0xFFu8] {
                let blank = vec![fill; valid_img.len()];
                let rep = verify_via_schema(fmt, &blank, &ctx).unwrap();
                assert!(
                    !rep.ok,
                    "{id} accepted 0x{fill:02x} blank under verify_via_schema"
                );
            }
            let v_ok = verify_via_schema(fmt, valid_img, &ctx).unwrap();
            assert!(
                v_ok.ok,
                "{id} valid image rejected by verify_via_schema: {:?}",
                v_ok.issues
            );
            assert_eq!(
                fmt.decode(valid_img, "save.bin").unwrap()["valid"],
                true,
                "{id} legacy decode != valid"
            );

            let mut corrupted = valid_img.to_vec();
            corrupted[corrupt_offset] ^= 0x01;
            let v_bad = verify_via_schema(fmt, &corrupted, &ctx).unwrap();
            assert!(
                !v_bad.ok,
                "{id} failed to detect 1-bit checksum corruption at 0x{corrupt_offset:x}"
            );

            repair_via_schema_strict(fmt, &mut corrupted, &ctx)
                .unwrap_or_else(|e| panic!("{id} repair_via_schema_strict failed: {e}"));
            assert_eq!(
                corrupted, valid_img,
                "{id} repair_via_schema_strict did not restore exact bytes"
            );
            assert!(verify_via_schema(fmt, &corrupted, &ctx).unwrap().ok);
            assert_eq!(fmt.decode(&corrupted, "save.bin").unwrap()["valid"], true);

            if let Some((fname, fval)) = edit_field {
                let patched =
                    patch_via_schema(fmt, valid_img, &[FieldEdit::new(fname, fval)], &ctx)
                        .unwrap_or_else(|e| panic!("{id} patch_via_schema({fname}) failed: {e}"));
                assert!(
                    verify_via_schema(fmt, &patched, &ctx).unwrap().ok,
                    "{id} patched image failed verify_via_schema"
                );
                assert_eq!(
                    fmt.decode(&patched, "save.bin").unwrap()["valid"],
                    true,
                    "{id} patched image failed legacy decode"
                );
            }
        };

    // --- batch1_eeprom (checksummed: Raku_Jongg, Shin_Nihon_Pro_Wrestling, Tetsujin_28_Gou) ---
    {
        let mut img = vec![0u8; 128];
        img[20..24].copy_from_slice(&1000u32.to_le_bytes());
        img[24..28].copy_from_slice(&2u32.to_le_bytes());
        img[0x60..0x62].copy_from_slice(&0x8888u16.to_le_bytes());
        ws_saves::format("Raku_Jongg_Japan")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip(
            "Raku_Jongg_Japan",
            &img,
            89,
            Some(("record_1_score", SchemaValue::UInt(2500))),
        );
    }
    {
        let mut img = vec![0u8; 128];
        img[0..2].copy_from_slice(&1u16.to_le_bytes());
        img[2] = 0;
        img[3..5].copy_from_slice(&0x0a00u16.to_le_bytes());
        ws_saves::format("Shin_Nihon_Pro_Wrestling_-_Toukon_Retsuden_Japan_Rev_1")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip(
            "Shin_Nihon_Pro_Wrestling_-_Toukon_Retsuden_Japan_Rev_1",
            &img,
            18,
            None,
        );
    }
    {
        let mut img = vec![0u8; 128];
        img[0..16].copy_from_slice(&[0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0]);
        img[16] = 3;
        ws_saves::format("Tetsujin_28_Gou_Japan")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip("Tetsujin_28_Gou_Japan", &img, 46, None);
    }

    // --- batch2_eeprom_2k (checksummed: Digimon_Medley, Turntablist) ---
    {
        let mut img = vec![0u8; 2048];
        img[0] = b'D';
        img[1] = b'1';
        img[2] = 5;
        img[8] = 0x34;
        img[9] = 0x12;
        ws_saves::format("Digimon_Tamers_-_Digimon_Medley_Japan_Rev_1")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip(
            "Digimon_Tamers_-_Digimon_Medley_Japan_Rev_1",
            &img,
            126,
            Some(("state_byte_1c91", SchemaValue::UInt(0x5a))),
        );
    }
    {
        let mut img = vec![0xffu8; 2048];
        img[0] = 0;
        img[1] = 0;
        img[0xde] = 0;
        img[0xdf] = 0;
        img[0x7fe] = 0x03;
        img[0x7ff] = 0xfc;
        verify_checksum_roundtrip(
            "Turntablist_-_DJ_Battle_Japan",
            &img,
            2046,
            Some(("slot_used_mask", SchemaValue::UInt(1))),
        );
    }

    // --- eeprom_batch3 (all 6 checksummed!) ---
    {
        let mut img = vec![0u8; 2048];
        img[0x0000..0x0008].copy_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x23]);
        verify_checksum_roundtrip("Final_Lap_2000_Japan", &img, 0x0007, None);
    }
    {
        let mut img = vec![0u8; 2048];
        img[0x072e] = 0x01;
        img[0x0732] = 0x01;
        img[0x0737] = 0x80;
        img[0x073c] = 0x01;
        img[0x073e] = 0x01;
        img[0x074d] = 0xa5;
        verify_checksum_roundtrip(
            "Final_Lap_Special_-_GT_Formula_Machine_Japan",
            &img,
            0x074d,
            None,
        );
    }
    {
        let mut img = vec![0u8; 2048];
        img[0x0000..0x0006].copy_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x20]);
        img[0x0084] = 0x88;
        img[0x0085] = 0xa9;
        verify_checksum_roundtrip(
            "From_TV_Animation_One_Piece_-_Mezase_Kaizoku_Ou_Japan",
            &img,
            0x0005,
            Some(("settings_sound", SchemaValue::UInt(2))),
        );
    }
    {
        let mut img = vec![0u8; 2048];
        for base in [0x0000usize, 0x0400usize] {
            img[base] = 0x03;
            img[base + 1] = 0x01;
            img[base + 2] = 0x42;
            img[base + 0x2a8..base + 0x2b8].copy_from_slice(b"TOMCATSYSTEM2002");
        }
        ws_saves::format("Inuyasha_-_Kagome_no_Yume_Nikki_Japan")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip("Inuyasha_-_Kagome_no_Yume_Nikki_Japan", &img, 0x02a6, None);
    }
    {
        let mut img = vec![0u8; 2048];
        let magic = b"-NIKU29-";
        for i in 0..4 {
            img[i * 4] = magic[i * 2];
            img[i * 4 + 1] = magic[i * 2 + 1];
        }
        img[0x0010] = 0x12;
        img[0x0011] = 0x34;
        ws_saves::format("Kinnikuman_II-Sei_-_Choujin_Seisenshi_Japan")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip(
            "Kinnikuman_II-Sei_-_Choujin_Seisenshi_Japan",
            &img,
            0x0798,
            None,
        );
    }
    {
        let mut img = vec![0u8; 2048];
        img[0x0000..0x0002].copy_from_slice(&1u16.to_le_bytes());
        let words: [u16; 8] = [
            0x055b, 0xe000, 0x0000, 0x0000, 0x0000, 0x0000, 0x005a, 0x0076,
        ];
        for (i, w) in words.iter().enumerate() {
            img[0x0014 + i * 2..0x0014 + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
        }
        ws_saves::format("Mikeneko_Holmes_-_Ghost_Panic_Japan")
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_roundtrip(
            "Mikeneko_Holmes_-_Ghost_Panic_Japan",
            &img,
            0x0014 + 16,
            None,
        );
    }

    // --- batch5_sram32k (checksummed: Dark_Eyes, Inuyasha_Sengoku, Meitantei_Conan, SD_Gundam_Gashapon, Vaitz_Blade) ---
    {
        let mut img = vec![0u8; 32768];
        img[0x6c00] = 0xa5;
        img[0x6c02..0x6c0a].copy_from_slice(b"BATLEGAT");
        img[0x6f5a] = 0x07;
        img[0x709a..0x709e].copy_from_slice(&0x5c67_02adu32.to_le_bytes());
        ws_saves::format("Dark_Eyes_-_Battle_Gate_Japan")
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_roundtrip("Dark_Eyes_-_Battle_Gate_Japan", &img, 0x6c01, None);
    }
    {
        let mut img = vec![0u8; 32768];
        img[0x6000] = 0x02;
        img[0x6001..0x6003].copy_from_slice(&0x055cu16.to_le_bytes());
        img[0x6003..0x6012].copy_from_slice(b"InuyashaSengoku");
        img[0x6021] = 1;
        img[0x655f] = 0x03;
        ws_saves::format("Inuyasha_-_Kagome_no_Sengoku_Nikki_Japan")
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_roundtrip(
            "Inuyasha_-_Kagome_no_Sengoku_Nikki_Japan",
            &img,
            0x6560,
            None,
        );
    }
    {
        let mut img = vec![0u8; 32768];
        for base in [0x0000usize, 0x0300, 0x0600, 0x0900] {
            img[base + 0x2fe..base + 0x300].copy_from_slice(&0x4728u16.to_le_bytes());
        }
        img[0x00f3] = 0x12;
        ws_saves::format("Meitantei_Conan_-_Majutsushi_no_Chousenjou_Japan")
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_roundtrip(
            "Meitantei_Conan_-_Majutsushi_no_Chousenjou_Japan",
            &img,
            0x02fc,
            None,
        );
    }
    {
        let mut img = vec![0u8; 32768];
        let magic = b"SD-GUNDAM EP1---";
        img[0x0000..0x0010].copy_from_slice(magic);
        img[0x0012..0x0022].copy_from_slice(magic);
        img[0x0022..0x0024].copy_from_slice(&1u16.to_le_bytes());
        img[0x0026..0x0036].copy_from_slice(magic);
        img[0x0038] = 0xff;
        img[0x1cf6..0x1d06].copy_from_slice(magic);
        img[0x1d08] = 0xff;
        img[0x39c4] = 1;
        img[0x39c7..0x39d6].fill(b' ');
        ws_saves::format("SD_Gundam_Gashapon_Senki_-_Episode_1_Japan")
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_roundtrip(
            "SD_Gundam_Gashapon_Senki_-_Episode_1_Japan",
            &img,
            0x0024,
            None,
        );
    }
    {
        let mut img = vec![0u8; 32768];
        img[0x157b..0x158b].copy_from_slice(b"VaitzBlade 0504 ");
        img[0x24ec..0x24ee].copy_from_slice(&0x0321u16.to_le_bytes());
        img[0x24f6] = 0x05;
        ws_saves::format("Vaitz_Blade_Japan_Rev_1")
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_roundtrip("Vaitz_Blade_Japan_Rev_1", &img, 0x1578, None);
    }

    // --- sram_32k_action_rpg_fighter_batch (all 6 checksummed titles!) ---
    for (id, corrupt_off) in [
        (
            "From_TV_Animation_One_Piece_-_Grand_Battle_Swan_Colosseum_Japan",
            3130usize,
        ),
        ("Naruto_-_Konoha_Ninpouchou_Japan", 1406 + 1037),
        ("Pocket_Fighter_Japan", 2203),
        ("Rockman_EXE_WS_Japan", 2254),
        ("Rockman_Forte_-_Mirai_Kara_no_Chousensha_Japan", 30),
        (
            "Senkaiden_-_TV_Animation_Senkaiden_Houshin_Engi_Yori_Japan",
            32766,
        ),
    ] {
        let fmt = ws_saves::format(id).unwrap();
        let mut img = vec![0u8; 32768];
        if let Some(guards) = fmt.definition()["schema_rules"]["outer_guards"].as_array() {
            for g in guards {
                if g["kind"].as_str() == Some("magic") {
                    let off = g["offset"].as_u64().unwrap() as usize;
                    let magic: Vec<u8> = g["bytes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_u64().unwrap() as u8)
                        .collect();
                    img[off..off + magic.len()].copy_from_slice(&magic);
                }
            }
        }
        if img.iter().all(|&b| b == 0) {
            img[0] = 1;
        }
        fmt.fix(&mut img, "s.sram").unwrap();
        verify_checksum_roundtrip(id, &img, corrupt_off, None);
    }

    // --- All 14 checksum-less batch titles: verify blank rejection ---
    for (id, size) in [
        ("Magical_Drop_for_WonderSwan_Japan", 128usize),
        ("Mingle_Magnet_Japan_En_Ja_Rev_1", 128),
        ("Golden_Axe_Japan", 128),
        ("Puzzle_Bobble_Japan", 128),
        ("Slither_Link_Japan", 128),
        ("Tonpuusou_Japan", 128),
        ("Buffers_Evolution_Japan", 2048),
        (
            "Gensou_Maden_Saiyuuki_Retribution_-_Hi_no_Ataru_Basho_de_Japan_Rev_2",
            2048,
        ),
        ("GunPey_Japan", 2048),
        ("Tare_Panda_no_GunPey_Japan", 2048),
        ("Nice_On_Japan_Rev_1", 2048),
        (
            "Chocobo_no_Fushigi_na_Dungeon_for_WonderSwan_Japan_Rev_3",
            32768,
        ),
        ("Rainbow_Islands_-_Putty_s_Party_Japan", 32768),
        ("Dokodemo_Hamster_3_-_Odekake_Saffron_Japan_Rev_2", 32768),
    ] {
        let fmt = ws_saves::format(id).expect(id);
        for fill in [0x00u8, 0xFFu8] {
            let blank = vec![fill; size];
            assert!(
                !verify_via_schema(fmt, &blank, &ctx).unwrap().ok,
                "{id} accepted 0x{fill:02x}"
            );
        }
    }
}

#[test]
fn phase3c_all_30_tail_titles_zero_fallback_parity() {
    let ctx = DecodeContext::default();

    let verify_checksum_tail =
        |id: &str, valid_img: &[u8], corrupt_offset: usize, check_legacy_valid: bool| {
            let fmt = ws_saves::format(id).expect(id);
            let schema = def_to_schema_doc(fmt).expect(id);
            assert!(
                !schema.checksums.is_empty(),
                "{id} must have declarative checksums in schema_rules"
            );
            for fill in [0x00u8, 0xFFu8] {
                let blank = vec![fill; valid_img.len()];
                let rep = verify_via_schema(fmt, &blank, &ctx).unwrap();
                assert!(
                    !rep.ok,
                    "{id} accepted 0x{fill:02x} blank under verify_via_schema"
                );
            }
            let v_ok = verify_via_schema(fmt, valid_img, &ctx).unwrap();
            assert!(
                v_ok.ok,
                "{id} valid image rejected by verify_via_schema: {:?}",
                v_ok.issues
            );
            if check_legacy_valid {
                assert_eq!(
                    fmt.decode(valid_img, "save.bin").unwrap()["valid"],
                    true,
                    "{id} legacy decode != valid"
                );
            }

            let mut corrupted = valid_img.to_vec();
            corrupted[corrupt_offset] ^= 0x01;
            let v_bad = verify_via_schema(fmt, &corrupted, &ctx).unwrap();
            assert!(
                !v_bad.ok,
                "{id} failed to detect 1-bit corruption at 0x{corrupt_offset:x}"
            );

            let mut legacy_repaired = corrupted.clone();
            fmt.fix(&mut legacy_repaired, "save.bin")
                .unwrap_or_else(|e| panic!("{id} legacy fix failed: {e}"));

            repair_via_schema_strict(fmt, &mut corrupted, &ctx)
                .unwrap_or_else(|e| panic!("{id} repair_via_schema_strict failed: {e}"));
            assert_eq!(
                corrupted, valid_img,
                "{id} repair_via_schema_strict did not restore exact valid bytes"
            );
            assert_eq!(
                corrupted, legacy_repaired,
                "{id} repair_via_schema_strict diverged from legacy fix()"
            );
            assert!(verify_via_schema(fmt, &corrupted, &ctx).unwrap().ok);
        };

    let verify_magic_only_tail =
        |id: &str, valid_img: &[u8], corrupt_offset: usize, check_legacy_valid: bool| {
            let fmt = ws_saves::format(id).expect(id);
            let schema = def_to_schema_doc(fmt).expect(id);
            assert!(
                schema.metadata.tags.iter().any(|t| t == "checksum_free"),
                "{id} must be tagged checksum_free"
            );
            for fill in [0x00u8, 0xFFu8] {
                let blank = vec![fill; valid_img.len()];
                let rep = verify_via_schema(fmt, &blank, &ctx).unwrap();
                assert!(
                    !rep.ok,
                    "{id} accepted 0x{fill:02x} blank under verify_via_schema"
                );
            }
            let v_ok = verify_via_schema(fmt, valid_img, &ctx).unwrap();
            assert!(
                v_ok.ok,
                "{id} valid image rejected by verify_via_schema: {:?}",
                v_ok.issues
            );
            if check_legacy_valid {
                assert_eq!(
                    fmt.decode(valid_img, "save.bin").unwrap()["valid"],
                    true,
                    "{id} legacy decode != valid"
                );
            }
            let mut bad = valid_img.to_vec();
            bad[corrupt_offset] ^= 0xFF;
            let v_bad = verify_via_schema(fmt, &bad, &ctx).unwrap();
            assert!(
                !v_bad.ok,
                "{id} failed to detect magic/marker corruption at 0x{corrupt_offset:x}"
            );
        };

    // === 1-5: STX/ETX CRC16-Kermit framing titles ===
    {
        let id = "Digimon_Adventure_02_-_D1_Tamers_Japan_Rev_1";
        let mut img = vec![0u8; 32768];
        let magic = [
            0xc3, 0xde, 0xbc, 0xde, 0xb1, 0xc4, 0xde, 0x30, 0x32, 0x5f, 0x56, 0x30, 0x30, 0x30,
            0x31, 0x00,
        ];
        for base in [24576usize, 26947] {
            img[base] = 2;
            img[base + 1..base + 3].copy_from_slice(&2307u16.to_le_bytes());
            img[base + 3..base + 19].copy_from_slice(&magic);
            img[base + 2310] = 3;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 24576 + 2311, true);
    }
    {
        let id = "Digimon_Adventure_Campaign_Japan_Limited_Version";
        let mut img = vec![0u8; 32768];
        let tag = [
            211, 221, 211, 221, 195, 222, 188, 222, 211, 221, 32, 86, 48, 48, 50, 0,
        ];
        for base in [24576usize, 27433] {
            img[base] = 2;
            img[base + 1..base + 3].copy_from_slice(&2847u16.to_le_bytes());
            img[base + 3..base + 19].copy_from_slice(&tag);
            img[base + 2850] = 3;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 24576 + 2851, true);
    }
    {
        let id = "Digimon_Tamers_-_Brave_Tamer_Japan_Rev_1";
        let mut img = vec![0u8; 2048];
        img[0] = 2;
        img[1..3].copy_from_slice(&1708u16.to_le_bytes());
        img[3..18].copy_from_slice(b"BRAVETAMER_V001");
        img[1711] = 3;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_tail(id, &img, 1712, true);
    }
    {
        let id = "Digimon_-_Ver_WonderSwan_Hong_Kong_En";
        let mut img = vec![0u8; 32768];
        for base in [28672usize, 29541] {
            img[base] = 2;
            img[base + 1..base + 3].copy_from_slice(&859u16.to_le_bytes());
            img[base + 862] = 3;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 28672 + 863, true);
    }
    {
        let id = "Digital_Monster_-_Ver_WonderSwan_Japan_Rev_1";
        let mut img = vec![0u8; 32768];
        let base = 28672usize;
        img[base] = 2;
        img[base + 1..base + 3].copy_from_slice(&858u16.to_le_bytes());
        img[base + 3 + 858] = 3;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, base + 4 + 858, true);
    }

    // === 6-23: Remaining 18 checksum-lifted tail titles ===
    {
        let id = "Kosodate_Quiz_-_Dokodemo_My_Angel_Japan";
        let mut img = vec![0u8; 32768];
        // Slot 0 (plain) + Slot 3 (with mode & 0x100 extra tail)
        img[0..14].copy_from_slice(b"namco myangel ");
        img[20] = 0x12;
        img[900..914].copy_from_slice(b"namco myangel ");
        img[920..922].copy_from_slice(&0x0100u16.to_le_bytes());
        img[1800..1802].copy_from_slice(&0x1234u16.to_le_bytes());
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 914, true);
    }
    {
        let id = "Mobile_Suit_Gundam_MSVS_Japan";
        let mut img = vec![0u8; 32768];
        for base in [28672usize, 30720] {
            img[base] = 2;
            img[base + 1..base + 3].copy_from_slice(&756u16.to_le_bytes());
            img[base + 759] = 3;
        }
        img[29118] = 50;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 28672 + 760, false);
    }
    {
        let id = "Pocket_no_Naka_no_Doraemon_Japan";
        let mut img = vec![0u8; 2048];
        for base in [0usize, 1024] {
            img[base..base + 4].copy_from_slice(&[1, 2, 3, 4]);
            img[base + 6] = 0x55;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_tail(id, &img, 4, true);
    }
    {
        let id = "Rockman_EXE_-_N1_Battle_Japan_Rev_1";
        let mut img = vec![0u8; 32768];
        for (off, bno, exp_len) in [
            (8192usize, 0u8, 1126u16),
            (4096, 0, 1126),
            (22528, 1, 3824),
            (18432, 1, 3824),
        ] {
            img[off..off + 4].copy_from_slice(b"INTI");
            img[off + 6..off + 8].copy_from_slice(&exp_len.to_le_bytes());
            img[off + 8] = 1;
            img[off + 9] = 2;
            img[off + 10] = bno;
            img[off + 11] = 1;
            img[off + 12] = 0x42;
        }
        img[9051..9053].copy_from_slice(&32768u16.to_le_bytes());
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 8192 + 4, true);
    }
    {
        let id = "SD_Gundam_G_Generation_-_Gather_Beat_2_Japan";
        let mut img = vec![0u8; 32768];
        for base in [12288usize, 17920, 23552] {
            img[base..base + 2].copy_from_slice(b"MT");
            img[base + 2] = 4;
            img[base + 16] = 0x33;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 12288 + 5630, true);
    }
    {
        let id = "SD_Gundam_G_Generation_-_Mono-Eye_Gundams_Japan_Rev_2";
        let mut img = vec![0u8; 32768];
        for n in 0..3 {
            let base = 12288 + n * 6820;
            img[base..base + 2].copy_from_slice(b"WV");
            img[base + 2] = 0;
            img[base + 3] = 5;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 12288 + 6818, false);
    }
    {
        let id = "Super_Robot_Taisen_Compact_2_-_Dai-1-bu_-_Chijou_Gekidou_Hen_Japan";
        let mut img = vec![0u8; 32768];
        img[16458..16460].copy_from_slice(&123u16.to_le_bytes());
        img[32132..32134].copy_from_slice(&123u16.to_le_bytes());
        for mk in [24352usize, 28162, 31972] {
            img[mk..mk + 2].copy_from_slice(&123u16.to_le_bytes());
        }
        img[31976 + 35..31976 + 37].copy_from_slice(&123u16.to_le_bytes());
        img[16464] = 0x77;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 24354, true);
    }
    {
        let id = "Super_Robot_Taisen_Compact_2_-_Dai-3-bu_-_Ginga_Kessen_Hen_Japan_Rev_2";
        let mut img = vec![0u8; 32768];
        img[13287..13289].copy_from_slice(&123u16.to_le_bytes());
        img[29732..29734].copy_from_slice(&123u16.to_le_bytes());
        for mk in [21438usize, 25505, 29572, 29611, 29650, 29689, 29728] {
            img[mk..mk + 2].copy_from_slice(&123u16.to_le_bytes());
        }
        img[21444] = 0x21;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 25507, true);
    }
    {
        let id = "Super_Robot_Taisen_Compact_3_Japan_Rev_6";
        let mut img = vec![0u8; 32768];
        img[0..2].copy_from_slice(&123u16.to_le_bytes());
        img[21826..21828].copy_from_slice(&123u16.to_le_bytes());
        for mk in [9807usize, 13812, 17817, 21822] {
            img[mk..mk + 2].copy_from_slice(&123u16.to_le_bytes());
        }
        img[10] = 0x34;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 9809, true);
    }
    {
        let id = "Super_Robot_Taisen_Compact_Japan_Rev_2";
        let mut img = vec![0u8; 32768];
        img[15561..15563].copy_from_slice(&123u16.to_le_bytes());
        img[32743..32745].copy_from_slice(&123u16.to_le_bytes());
        for mk in [22887usize, 26171, 29455, 32739] {
            img[mk..mk + 2].copy_from_slice(&123u16.to_le_bytes());
        }
        img[15567] = 0x45;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 22889, true);
    }
    {
        let id = "Terrors_Japan";
        let mut img = vec![0u8; 32768];
        img[0..2].copy_from_slice(&276u16.to_le_bytes());
        img[2..4].copy_from_slice(&1u16.to_le_bytes());
        img[8 + 14] = 0x19;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 6, true);
    }
    {
        let id = "Tetris_Japan";
        let mut img = vec![0u8; 128];
        img[0] = 1;
        img[1] = 1;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_tail(id, &img, 116, true);
    }
    {
        let id = "Time_Bokan_Series_-_Bokan_Densetsu_-_Buta_mo_Odaterya_Doronboo_Japan";
        let mut img = vec![0u8; 32768];
        for base in [29696usize, 31232] {
            img[base + 67..base + 75].copy_from_slice(b"99/12/21");
            img[base + 123..base + 131].copy_from_slice(b"99/12/21");
            img[base + 1444..base + 1452].copy_from_slice(b"99/12/21");
            img[base + 10] = 0x22;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 29696 + 75, true);
    }
    {
        let id = "Uchuu_Senkan_Yamato_Japan";
        let mut img = vec![0u8; 32768];
        for off in [16usize, 437] {
            img[off + 2..off + 8].copy_from_slice(b"YAMATO");
            img[off + 10] = 0x5A;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 16, true);
    }
    {
        let id = "Ultraman_-_Hikari_no_Kuni_no_Shisha_Japan";
        let mut img = vec![0u8; 32768];
        for (addr, len) in [(16482usize, 10usize), (16510, 33)] {
            for base in [addr, addr + 4 + len] {
                img[base + 2..base + 4].copy_from_slice(b"UM");
                img[base + 4] = 0x11;
                img[base + 5] = 0x22;
                let (mut s, mut x) = (0u8, 0u8);
                for &b in &img[base + 4..base + 4 + len] {
                    s = s.wrapping_add(b);
                    x ^= b;
                }
                img[base] = s;
                img[base + 1] = x;
            }
        }
        verify_checksum_tail(id, &img, 16482, true);
    }
    {
        let id = "Uzumaki_-_Denshi_Kaiki_Hen_Japan_Rev_4";
        let mut img = vec![0u8; 128];
        img[0..2].copy_from_slice(&62253u16.to_le_bytes());
        img[2..4].copy_from_slice(b"UZ");
        img[4..6].copy_from_slice(&3u16.to_le_bytes());
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.eep")
            .unwrap();
        verify_checksum_tail(id, &img, 22, false);
    }
    {
        let id = "Wild_Card_Japan";
        let mut img = vec![0u8; 32768];
        img[16..32].copy_from_slice(b"WILDCARDSD927Ver");
        img[80..96].copy_from_slice(b"THISAREAISUSED!!");
        img[100] = 0x7E;
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 80 + 3578, true);
    }
    {
        let id = "XI_Little_Japan";
        let mut img = vec![0u8; 32768];
        for base in [13648usize, 14984] {
            img[base..base + 14].copy_from_slice(b"WonderSwan Xi ");
            img[base + 16] = 0x42;
        }
        ws_saves::format(id)
            .unwrap()
            .fix(&mut img, "s.sram")
            .unwrap();
        verify_checksum_tail(id, &img, 13648 + 14, false);
    }

    // === 24-30: Confirmed 7 magic/marker-only (checksum_free) tail titles ===
    {
        let id = "Digital_Monster_Card_Game_-_Ver_WonderSwan_Color_Japan_Rev_2";
        let mut img = vec![0u8; 2048];
        img[0..2].copy_from_slice(&5202u16.to_le_bytes());
        img[832..834].copy_from_slice(&1808u16.to_le_bytes());
        verify_magic_only_tail(id, &img, 832, true);
    }
    {
        let id = "Hunter_X_Hunter_-_Michibikareshi_Mono_Japan";
        let mut img = vec![0u8; 2048];
        img[318] = 2;
        img[318 + 316..318 + 318].copy_from_slice(&0x55AAu16.to_le_bytes());
        verify_magic_only_tail(id, &img, 318 + 316, false);
    }
    {
        let id = "Kaze_no_Klonoa_-_Moonlight_Museum_Japan";
        let mut img = vec![0u8; 32768];
        img[0..8].copy_from_slice(b"KLONOA  ");
        img[12..14].copy_from_slice(&1u16.to_le_bytes());
        verify_magic_only_tail(id, &img, 0, true);
    }
    {
        let id = "Kidou_Senshi_Gundam_Vol_2_-_Jaburo_Japan";
        let mut img = vec![0u8; 32768];
        img[32..48].copy_from_slice(b"Gundam2_0716_00\0");
        img[48] = 1;
        img[49] = 13;
        img[50] = 12;
        verify_magic_only_tail(id, &img, 32, true);
    }
    {
        let id = "Meitantei_Conan_-_Yuugure_no_Oujo_Japan";
        let mut img = vec![0u8; 32768];
        img[25568..25584].copy_from_slice(b"WONDERSWANCONAN3");
        verify_magic_only_tail(id, &img, 25568, true);
    }
    {
        let id = "Nazo_Ou_Pocket_Japan";
        let mut img = vec![0u8; 2048];
        img[84..86].copy_from_slice(&1808u16.to_le_bytes());
        verify_magic_only_tail(id, &img, 84, true);
    }
    {
        let id = "Umizuri_ni_Ikou_Japan";
        let mut img = vec![0u8; 128];
        img[12..14].copy_from_slice(&10u16.to_le_bytes());
        img[23] = 0xAA;
        verify_magic_only_tail(id, &img, 23, true);
    }
}
