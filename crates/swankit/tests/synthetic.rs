use serde_json::json;
#[cfg(feature = "saves")]
use serde_json::Value;
use swankit::{extract, Toolkit};

fn rom() -> Vec<u8> {
    let mut b = vec![0; 65536];
    b[65520..].copy_from_slice(&[0xea, 0, 0, 0, 0xf0, 0, 1, 0, 2, 1, 0, 0, 0, 1, 0, 0]);
    let sum = b[..65534]
        .iter()
        .fold(0u16, |s, &v| s.wrapping_add(u16::from(v)));
    b[65534..].copy_from_slice(&sum.to_le_bytes());
    b
}
#[test]
fn composed_detection_and_typed_info_preserve_rom_policy() {
    assert!(extract::grayscale(1).is_err());
    assert!(extract::grayscale(usize::MAX).is_err());
    let t = Toolkit::new().unwrap();
    let mut b = rom();
    assert!(t
        .catalog()
        .module(swankit::text::catalog::FONT_STRIP)
        .is_some());
    assert!(t
        .catalog()
        .module(swankit::sound::catalog::SDK_SEQUENCE)
        .is_some());
    assert!(t
        .catalog()
        .module(swankit::compress::catalog::OKUMURA_ID)
        .is_some());
    assert_eq!(
        t.detect(&b, Some("ips")).selected.as_deref(),
        Some("ws-rom")
    );
    let info = t.info(&b).unwrap();
    assert!(info.checksum_ok);
    assert!(!info.declared_size_matches);
    b[0] = 1;
    assert!(!t.info(&b).unwrap().checksum_ok);
    assert_eq!(
        t.detect(b"PATCHEOF", None).selected.as_deref(),
        Some("ws-patch-ips")
    );
    assert!(t.detect(b"PATCH", Some("ips")).selected.is_none());
    assert!(t.detect(&[0; 16], Some("wsc")).selected.is_none());
    assert!(t.detect(&[0x7f, 0xff], None).selected.is_none());
    assert!(t.info(&[0; 16]).is_err());
}
#[test]
fn codec_definitions_dispatch_all_grammars_and_bound_outputs() {
    for (codec, stored, size) in [
        (
            "lz-word16-msb",
            swankit::compress::lz_word16_msb::encode(b"abcabc").unwrap(),
            None,
        ),
        (
            "lz-rle-7f",
            swankit::compress::lz_rle_7f::encode(b"abcabc").unwrap(),
            None,
        ),
        (
            "lz-bits-16",
            swankit::compress::lz_bits_16::encode(b"abcabc").unwrap(),
            None,
        ),
        (
            "lzss-u16-zero",
            swankit::compress::lzss_u16_zero::encode(b"abcabc").unwrap(),
            Some(6),
        ),
        (
            "lzss-12",
            swankit::compress::lzss_12::encode(b"abcabc").unwrap(),
            Some(6),
        ),
        (
            "okumura-lzss",
            swankit::compress::okumura::encode(b"abcabc", swankit::compress::BitOrder::LsbFirst, 0),
            Some(6),
        ),
    ] {
        let value = json!({"schema":"swankit-codec-def/1","codec":codec,"length":stored.len(),"max_output":6,"decoded_size":size});
        let def: extract::CodecDefinition =
            extract::definition(&serde_json::to_vec(&value).unwrap()).unwrap();
        let out = def.decode(&stored).unwrap();
        assert_eq!(out.bytes, b"abcabc");
        assert_eq!(out.consumed, stored.len());
        let mut def = def;
        def.max_output = 5;
        assert!(def.decode(&stored).is_err());
        def.max_output = 6;
        def.offset = usize::MAX;
        assert!(def.decode(&stored).is_err());
    }
}
#[test]
fn word_flag_definition_starts_at_mode_and_refuses_external_history() {
    let value = json!({"schema":"swankit-codec-def/1","codec":"lz-word16-msb",
        "offset":2,"length":8,"max_output":4});
    let mut def: extract::CodecDefinition =
        extract::definition(&serde_json::to_vec(&value).unwrap()).unwrap();
    let src = [0x34, 0x12, 1, 0, 0x80, 42, 0xf0, 0xff, 0, 0, 0xaa];
    let t = Toolkit::new().unwrap();
    let got = t.extract_codec(&src, &def).unwrap();
    assert_eq!(got.bytes, [42; 4]);
    assert_eq!(got.consumed, 8);
    def.history = vec![42];
    assert!(t.extract_codec(&src, &def).is_err());
    def.history.clear();
    def.length = 7;
    assert!(t.extract_codec(&src, &def).is_err());
}
#[test]
fn zero_terminated_byte_codec_dispatch() {
    let value = json!({"schema":"swankit-codec-def/1","codec":"lz-u8-zero",
        "offset":1,"length":7,"max_output":8});
    let mut def: extract::CodecDefinition =
        extract::definition(&serde_json::to_vec(&value).unwrap()).unwrap();
    let source = [0xee, 2, b'A', b'B', 0x83, 1, 0, 0xaa];
    let out = Toolkit::new()
        .unwrap()
        .extract_codec(&source, &def)
        .unwrap();
    assert_eq!(out.bytes, b"ABABABAB");
    assert_eq!(out.consumed, 6);
    def.max_output = 7;
    assert!(def.decode(&source).is_err());
    def.max_output = 8;
    def.length = 5;
    assert!(def.decode(&source).is_err());
    def.length = 8;
    assert!(def.decode(&source).is_err());
}

#[test]
fn sound_definitions_produce_structured_records_and_reject_truncation() {
    for (kind, bytes) in [
        ("sdk-sequence", vec![0xff, 0]),
        ("cell-sequence", vec![0xff, 0, 0xff, 0xff]),
        ("byte-sequence", vec![0x9b]),
    ] {
        let def: extract::SoundDefinition = extract::definition(
            &serde_json::to_vec(
                &json!({"schema":"swankit-sound-def/1","format":kind,"length":bytes.len()}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(def.extract(&bytes).unwrap()["terminated"], true);
        assert!(def.extract(&bytes[..bytes.len() - 1]).is_err());
    }
    let def: extract::SoundDefinition =
        extract::definition(br#"{"schema":"swankit-sound-def/1","format":"wave","length":16}"#)
            .unwrap();
    assert_eq!(def.extract(&[0x21; 16]).unwrap()["waves"][0][0], 1);
    assert!(extract::definition::<extract::SoundDefinition>(br#"{"unknown":1}"#).is_err());
}

#[test]
fn unsigned_pcm_selection_has_its_own_module_and_checked_definition() {
    let toolkit = Toolkit::new().unwrap();
    assert!(toolkit
        .catalog()
        .module(swankit::sound::catalog::UNSIGNED_PCM)
        .is_some());
    let def: extract::SoundDefinition = extract::definition(
        br#"{"schema":"swankit-sound-def/1","format":"unsigned-pcm","length":2,"sample_rate":12000}"#,
    )
    .unwrap();
    let result = toolkit.extract_sound(&[0, 255], &def).unwrap();
    assert_eq!(result["samples"], json!([-32768, 32512]));
    assert_eq!(result["sample_rate"], 12000);
}

#[cfg(feature = "saves")]
#[test]
fn save_media_validity_exclusions_and_transactional_edits() {
    let toolkit = Toolkit::new().unwrap();
    let mut definition = save_definition_with_checksum();
    let format = swankit::saves::Format::from_json(&definition.to_string()).unwrap();
    let context = swankit::saves::DecodeContext::default();
    let mut bytes = vec![0; 128];
    bytes[1] = 1;
    bytes[0] = 165 ^ 1;
    assert_eq!(
        toolkit.detect(&bytes, None).selected.as_deref(),
        Some("ws-save-image")
    );
    assert!(toolkit.detect(&bytes, None).save_media.len() > 1);
    assert!(format
        .recognize_with_context(&bytes, "save.eeprom", &context)
        .unwrap()
        .is_some());
    let updated = toolkit
        .set_save(&format, &bytes, "save.eeprom", &context, 0, &json!(7))
        .unwrap();
    assert_eq!(updated[1], 7);
    assert_eq!(bytes[1], 1);
    assert_eq!(updated[0], 165 ^ 7);
    assert!(toolkit
        .set_save(&format, &bytes, "save.eeprom", &context, 0, &json!(256))
        .is_err());
    assert!(toolkit
        .set_save(&format, &[0; 7], "save.eeprom", &context, 0, &json!(7))
        .is_err());
    bytes[0] = 0;
    assert!(format
        .recognize_with_context(&bytes, "save.eeprom", &context)
        .unwrap()
        .is_none());
    let fixed = toolkit
        .fix_save(&format, &bytes, "save.eeprom", &context)
        .unwrap();
    assert_eq!(fixed[0], 165 ^ 1);
    assert!(toolkit.auto_save(&[0; 7], "save.eeprom", &context).is_err());
    definition["validity"]["exclude"] = json!(["valid", "checksum_ok", "checks"]);
    let excluded = swankit::saves::Format::from_json(&definition.to_string()).unwrap();
    assert!(excluded
        .recognize_with_context(&fixed, "save.eeprom", &context)
        .unwrap()
        .is_none());
    definition["validity"]["policy"] = json!("unknown");
    let unsupported = swankit::saves::Format::from_json(&definition.to_string()).unwrap();
    assert!(unsupported
        .recognize_with_context(&fixed, "save.eeprom", &context)
        .is_err());
    definition["validity"]["policy"] = json!("schema");
    definition["validity"]["exclude"] = json!([7]);
    let malformed = swankit::saves::Format::from_json(&definition.to_string()).unwrap();
    assert!(malformed
        .recognize_with_context(&fixed, "save.eeprom", &context)
        .is_err());
    assert!(swankit::save::context_from_json(
        br#"{"schema":"swankit-save-context/1","tables":{"bad":[256]}}"#
    )
    .is_err());
}

#[cfg(feature = "saves")]
#[test]
fn every_edit_path_refuses_an_unusable_input_before_edit_or_repair() {
    // A same-size image of another medium: the definition's own validity
    // schema rejects it, while its repair would make it look usable.
    let toolkit = Toolkit::new().unwrap();
    let format =
        swankit::saves::Format::from_json(&save_definition_with_checksum().to_string()).unwrap();
    let context = swankit::saves::DecodeContext::default();
    let mut foreign = vec![0x5a; 128];
    foreign[0] = 0;
    assert!(format
        .recognize_with_context(&foreign, "save.eeprom", &context)
        .unwrap()
        .is_none());
    let mut repaired = foreign.clone();
    format
        .fix_with_context(&mut repaired, "save.eeprom", &context)
        .unwrap();
    assert!(format
        .recognize_with_context(&repaired, "save.eeprom", &context)
        .unwrap()
        .is_some());
    let options = [
        swankit::SaveEditOptions::DEFAULT,
        swankit::SaveEditOptions {
            repair: false,
            ..Default::default()
        },
        swankit::SaveEditOptions {
            skip_validation: true,
            ..Default::default()
        },
        swankit::SaveEditOptions {
            skip_validation: true,
            repair: false,
            all_copies: false,
        },
    ];
    for option in options {
        let error = toolkit
            .set_save_with_options(
                &format,
                &foreign,
                "save.eeprom",
                &context,
                0,
                &json!(7),
                option,
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("input save has no usable record under definition synthetic")
                && error.contains("marks the image invalid"),
            "{option:?}: {error}"
        );
        let error = toolkit
            .set_save_unrepaired(
                &format,
                &foreign,
                "save.eeprom",
                &context,
                0,
                &json!(7),
                option,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("input save has no usable record"), "{error}");
    }
    assert!(toolkit
        .set_save(&format, &foreign, "save.eeprom", &context, 0, &json!(7))
        .is_err());
    // The same edit on a usable input still succeeds and re-signs the checksum.
    let usable = toolkit
        .set_save(&format, &repaired, "save.eeprom", &context, 0, &json!(7))
        .unwrap();
    let mut expected = repaired.clone();
    expected[1] = 7;
    expected[0] ^= 0x5a ^ 7;
    assert_eq!(usable, expected);
    // Repair keeps its documented purpose: a damaged image is repaired and
    // checked after repair.
    assert_eq!(
        toolkit
            .fix_save(&format, &foreign, "save.eeprom", &context)
            .unwrap(),
        repaired
    );
}

#[test]
fn v2_constraint_rejects_by_default_and_explicit_override_keeps_storage_checks() {
    let toolkit = Toolkit::new().unwrap();
    let mut definition = save_definition();
    definition["schema"] = json!("swankit-save-def/2");
    definition["fields"][0]["size"] = json!(2);
    definition["fields"][0]["encoding"] = json!("u16le");
    definition["fields"][0]["constraint"] =
        json!({"kind":"unsigned-range","minimum":0,"maximum":1079});
    let format = swankit::saves::Format::from_json(&definition.to_string()).unwrap();
    let context = swankit::saves::DecodeContext::default();
    let mut bytes = vec![0u8; 128];
    bytes[0] = 165;
    bytes[1] = 1;
    assert!(toolkit
        .set_save(&format, &bytes, "save.eeprom", &context, 0, &json!(1080))
        .is_err());
    let valid = toolkit
        .set_save(&format, &bytes, "save.eeprom", &context, 0, &json!(720))
        .unwrap();
    assert_eq!(&valid[1..3], &[0xd0, 0x02]);
    let updated = toolkit
        .set_save_with_options(
            &format,
            &bytes,
            "save.eeprom",
            &context,
            0,
            &json!(1080),
            swankit::SaveEditOptions {
                skip_validation: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(&updated[1..3], &[0x38, 0x04]);
    assert!(toolkit
        .set_save_with_options(
            &format,
            &bytes,
            "save.eeprom",
            &context,
            0,
            &json!(65536),
            swankit::SaveEditOptions {
                skip_validation: true,
                ..Default::default()
            }
        )
        .is_err());
}

#[test]
fn v2_enum_bcd_and_named_copy_group_have_explicit_semantics() {
    let toolkit = Toolkit::new().unwrap();
    let context = swankit::saves::DecodeContext::default();
    let mut bytes = vec![0u8; 128];
    bytes[0] = 165;
    bytes[1] = 1;
    let mut enum_def = save_definition();
    enum_def["schema"] = json!("swankit-save-def/2");
    enum_def["fields"][0]["constraint"] = json!({"kind":"enum","values":[0,1,2]});
    let enum_format = swankit::saves::Format::from_json(&enum_def.to_string()).unwrap();
    assert!(toolkit
        .set_save(&enum_format, &bytes, "save.eeprom", &context, 0, &json!(3))
        .is_err());
    assert!(toolkit
        .set_save(&enum_format, &bytes, "save.eeprom", &context, 0, &json!(2))
        .is_ok());

    let mut bcd_def = save_definition();
    bcd_def["schema"] = json!("swankit-save-def/2");
    bcd_def["fields"][0]["size"] = json!(4);
    bcd_def["fields"][0]["encoding"] = json!("packed BCD, low byte first");
    bcd_def["fields"][0]["type"] = json!("bytes");
    bcd_def["fields"][0]["constraint"] = json!({"kind":"packed-bcd","digits":8,"byte_order":"little","minimum":0,"maximum":99999999});
    let bcd_format = swankit::saves::Format::from_json(&bcd_def.to_string()).unwrap();
    let valid_bcd = json!([0x20, 0x07, 0, 0]);
    assert!(toolkit
        .set_save(&bcd_format, &bytes, "save.eeprom", &context, 0, &valid_bcd)
        .is_ok());
    let invalid_bcd = json!([0xa0, 0, 0, 0]);
    assert!(toolkit
        .set_save(
            &bcd_format,
            &bytes,
            "save.eeprom",
            &context,
            0,
            &invalid_bcd
        )
        .is_err());
    assert!(toolkit
        .set_save_with_options(
            &bcd_format,
            &bytes,
            "save.eeprom",
            &context,
            0,
            &invalid_bcd,
            swankit::SaveEditOptions {
                skip_validation: true,
                ..Default::default()
            }
        )
        .is_ok());

    let mut group_def = save_definition();
    group_def["schema"] = json!("swankit-save-def/2");
    for (name, offset) in [("setting.copy_b", 10), ("setting.copy_c", 40)] {
        group_def["fields"].as_array_mut().unwrap().push(
            json!({"name":name,"medium":"cart EEPROM","offset":offset,"size":1,"encoding":"u8"}),
        );
    }
    group_def["copy_groups"] =
        json!([{"name":"setting.copies","fields":["setting","setting.copy_b","setting.copy_c"]}]);
    let group_format = swankit::saves::Format::from_json(&group_def.to_string()).unwrap();
    let scalar = toolkit
        .set_save(&group_format, &bytes, "save.eeprom", &context, 0, &json!(7))
        .unwrap();
    assert_eq!(
        (scalar[1], scalar[10], scalar[40]),
        (7, bytes[10], bytes[40])
    );
    let copied = toolkit
        .set_save_with_options(
            &group_format,
            &bytes,
            "save.eeprom",
            &context,
            0,
            &json!(7),
            swankit::SaveEditOptions {
                all_copies: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((copied[1], copied[10], copied[40]), (7, 7, 7));
}

#[cfg(feature = "saves")]
fn save_definition() -> Value {
    json!({
        "schema": "swankit-save-def/2",
        "id": "synthetic",
        "implementation": "declarative",
        "media": [{"kind": "cartridge-eeprom", "sizes": [128]}],
        "fields": [{
            "name": "setting",
            "medium": "cart EEPROM",
            "offset": 1,
            "size": 1,
            "type": "unsigned",
            "encoding": "u8",
            "meaning": "setting",
            "confidence": "synthetic",
            "evidence": "synthetic"
        }],
        "records": [],
        "blocks": [],
        "checksums": {},
        "primitives": {},
        "validity": {"policy": "schema", "exclude": ["working_copy"]},
        "schema_rules": {
            "outer_guards": [{"kind": "magic", "offset": 0, "bytes": [165]}],
            "checksums": [],
            "repair_supported": true,
            "tags": ["checksum_free"]
        }
    })
}

#[cfg(feature = "saves")]
fn save_definition_with_checksum() -> Value {
    let mut def = save_definition();
    def["schema_rules"] = json!({
        "outer_guards": [],
        "checksums": [{
            "name": "hdr_xor8",
            "algorithm": {"kind": "xor8"},
            "covered_ranges": [{"start": 1, "end": 128}],
            "stored_offset": 0,
            "stored_width": 1,
            "endian": "little",
            "seed": 165
        }],
        "repair_supported": true,
        "tags": []
    });
    def
}

#[test]
fn counted_word_definition_anchors_source_window_and_refuses_history() {
    let value = json!({"schema":"swankit-codec-def/1","codec":"lz-word-counted", "offset":0xfffa,"length":6,"max_output":2});
    let mut def: extract::CodecDefinition =
        extract::definition(&serde_json::to_vec(&value).unwrap()).unwrap();
    let mut src = vec![0; 0x10001];
    src[0xfffa..0x10000].copy_from_slice(&[1, 0, 1, 0, 7, 9]);
    assert_eq!(
        Toolkit::new()
            .unwrap()
            .extract_codec(&src, &def)
            .unwrap()
            .bytes,
        [7, 9]
    );
    def.history = vec![0, 0];
    assert!(def.decode(&src).is_err());
    def.history.clear();
    def.offset = 0xfffb;
    src[0xfffb..0x10001].copy_from_slice(&[1, 0, 1, 0, 7, 9]);
    assert!(def.decode(&src).is_err());
}

#[test]
fn extended_lzss_definition_requires_explicit_length_and_known_history() {
    let toolkit = Toolkit::new().unwrap();
    let base = json!({"schema":"swankit-codec-def/1","codec":"lzss-12-ext",
        "offset":1,"length":4,"decoded_size":4,"max_output":4});
    let parse = |value: &serde_json::Value| -> extract::CodecDefinition {
        extract::definition(&serde_json::to_vec(value).unwrap()).unwrap()
    };
    let source = [0xff, 2, b'A', 0, 0x10, 0xee];
    let got = toolkit.extract_codec(&source, &parse(&base)).unwrap();
    assert_eq!(got.bytes, b"AAAA");
    assert_eq!(got.consumed, 4);
    let mut value = base.clone();
    value.as_object_mut().unwrap().remove("decoded_size");
    assert!(toolkit.extract_codec(&source, &parse(&value)).is_err());
    value["decoded_length"] = json!(4);
    assert!(
        extract::definition::<extract::CodecDefinition>(&serde_json::to_vec(&value).unwrap())
            .is_err()
    );
    for (field, invalid) in [
        ("max_output", 3),
        ("length", 3),
        ("offset", 6),
        ("max_output", 65537),
    ] {
        let mut value = base.clone();
        value[field] = json!(invalid);
        assert!(
            toolkit.extract_codec(&source, &parse(&value)).is_err(),
            "{field}={invalid}"
        );
    }
    let mut value = base.clone();
    value["history"] = json!(vec![0; 65537]);
    assert!(toolkit.extract_codec(&source, &parse(&value)).is_err());
    value = base.clone();
    value["offset"] = json!(0);
    value["length"] = json!(3);
    value["decoded_size"] = json!(3);
    assert!(toolkit
        .extract_codec(&[1, 0, 0x10], &parse(&value))
        .is_err());
    value["history"] = json!([90]);
    let got = toolkit
        .extract_codec(&[1, 0, 0x10], &parse(&value))
        .unwrap();
    assert_eq!(got.bytes, b"ZZZ");
    assert_eq!(got.consumed, 3);
    value["decoded_size"] = json!(0);
    let got = toolkit
        .extract_codec(&[], &{
            let mut d = parse(&value);
            d.length = 0;
            d
        })
        .unwrap();
    assert!(got.bytes.is_empty());
    assert_eq!(got.consumed, 0);
    value["history"] = json!([]);
    value["decoded_size"] = json!(2);
    value["length"] = json!(5);
    let got = toolkit
        .extract_codec(&[2, b'A', 0, 0, 0], &parse(&value))
        .unwrap();
    assert_eq!(got.bytes, b"AA");
    assert_eq!(got.consumed, 5);
    value["length"] = json!(4);
    assert!(toolkit
        .extract_codec(&[2, b'A', 0, 0], &parse(&value))
        .is_err());
    // Existing explicit tag retains its opposite flag polarity and token grammar.
    value = base;
    value["codec"] = json!("lzss-12");
    value["offset"] = json!(0);
    let got = toolkit
        .extract_codec(&[1, b'A', 0, 0], &parse(&value))
        .unwrap();
    assert_eq!(got.bytes, b"AAAA");
    assert_eq!(got.consumed, 4);
}

#[test]
fn extended_lzss_catalog_is_explicit_and_decode_only() {
    let t = Toolkit::new().unwrap();
    let id = swankit::compress::catalog::LZSS_12_EXT_ID;
    let module = t.catalog().module(id).unwrap();
    let support = module.embedded_support.unwrap();
    assert!(
        support.capabilities.decode && support.capabilities.parse && support.capabilities.corpus
    );
    assert!(
        !support.capabilities.edit
            && support.capabilities.write
            && !support.capabilities.round_trip
            && !support.capabilities.bindings
    );
    assert_eq!(support.local_discriminator, "lzss-12-ext");
    assert_eq!(
        support.corpus_evidence.unwrap().handler,
        "ws-compress-lzss-12-ext"
    );
    assert!(
        module.operations.is_empty()
            && module.writer_contract.is_none()
            && module.descriptor.is_none()
    );
    assert!(t.detect(&[2, b'A', 0, 0x10], None).selected.is_none());
}

#[test]
fn flag16_distance11_definition_is_explicit_decode_only() {
    let toolkit = Toolkit::new().unwrap();
    let definition: extract::CodecDefinition = extract::definition(
        br#"{"schema":"swankit-codec-def/1","codec":"flag16-distance11","length":8,"max_output":5}"#,
    )
    .unwrap();
    let decoded = toolkit
        .extract_codec(&[1, 5, 0, 2, 0, b'A', 0, 8], &definition)
        .unwrap();
    assert_eq!(decoded.bytes, b"AAAAA");
    assert_eq!(decoded.consumed, 8);

    let mut invalid: serde_json::Value = serde_json::from_slice(
        br#"{"schema":"swankit-codec-def/1","codec":"flag16-distance11","length":8,"decoded_size":4,"max_output":5}"#,
    )
    .unwrap();
    let def: extract::CodecDefinition =
        extract::definition(&serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(toolkit
        .extract_codec(&[1, 5, 0, 2, 0, b'A', 0, 8], &def)
        .is_err());
    invalid["decoded_size"] = json!(5);
    let def: extract::CodecDefinition =
        extract::definition(&serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert_eq!(
        toolkit
            .extract_codec(&[1, 5, 0, 2, 0, b'A', 0, 8], &def)
            .unwrap()
            .bytes,
        b"AAAAA"
    );

    let id = swankit::compress::catalog::FLAG16_DISTANCE11_ID;
    let module = toolkit.catalog().module(id).unwrap();
    let support = module.embedded_support.unwrap();
    assert_eq!(support.local_discriminator, "flag16-distance11");
    assert!(
        support.capabilities.parse && support.capabilities.decode && support.capabilities.corpus
    );
    assert!(
        !support.capabilities.edit
            && support.capabilities.write
            && !support.capabilities.round_trip
    );
    assert!(module.operations.is_empty() && module.writer_contract.is_none());
    assert!(toolkit
        .detect(&[1, 5, 0, 2, 0, b'A', 0, 8], None)
        .selected
        .is_none());
}

#[test]
fn mask16_fill_definition_is_explicit_decode_only() {
    let toolkit = Toolkit::new().unwrap();
    let mut stored = vec![1, 0xee, 0x01, 0x80];
    stored.extend(0..7);
    stored.extend(7..14);
    let definition: extract::CodecDefinition = extract::definition(
        br#"{"schema":"swankit-codec-def/1","codec":"mask16-fill","length":18,"max_output":16}"#,
    )
    .unwrap();
    let decoded = toolkit.extract_codec(&stored, &definition).unwrap();
    let mut expected: Vec<u8> = (0..7).collect();
    expected.extend_from_slice(&[0xee, 0xee]);
    expected.extend(7..14);
    assert_eq!(decoded.bytes, expected);
    assert_eq!(decoded.consumed, stored.len());

    for def_json in [
        br#"{"schema":"swankit-codec-def/1","codec":"mask16-fill","length":18,"decoded_size":15,"max_output":16}"#.as_slice(),
        br#"{"schema":"swankit-codec-def/1","codec":"mask16-fill","length":18,"max_output":16,"history":[0]}"#.as_slice(),
    ] {
        let invalid: extract::CodecDefinition = extract::definition(def_json).unwrap();
        assert!(toolkit.extract_codec(&stored, &invalid).is_err());
    }
    let zero: extract::CodecDefinition = extract::definition(
        br#"{"schema":"swankit-codec-def/1","codec":"mask16-fill","length":1,"max_output":65536}"#,
    )
    .unwrap();
    assert!(toolkit.extract_codec(&[0], &zero).is_err());
    let bounded: extract::CodecDefinition = extract::definition(
        br#"{"schema":"swankit-codec-def/1","codec":"mask16-fill","length":1,"max_output":15}"#,
    )
    .unwrap();
    assert!(toolkit.extract_codec(&[1], &bounded).is_err());

    let module = toolkit
        .catalog()
        .module(swankit::compress::catalog::MASK16_FILL_ID)
        .unwrap();
    let support = module.embedded_support.unwrap();
    assert_eq!(support.local_discriminator, "mask16-fill");
    assert!(support.capabilities.parse && support.capabilities.decode);
    assert!(!support.capabilities.edit && support.capabilities.write);
    assert!(!support.capabilities.round_trip && !support.capabilities.bindings);
    assert!(module.operations.is_empty() && module.writer_contract.is_none());
    assert!(toolkit.detect(&stored, None).selected.is_none());
}

#[test]
fn bps_detection_creation_and_application_work_via_toolkit() {
    let toolkit = Toolkit::new().unwrap();
    let module = toolkit
        .catalog()
        .module(swankit::patch::catalog::BPS_ID)
        .unwrap();
    let desc = module.descriptor.unwrap();
    assert!(
        desc.capabilities.parse
            && desc.capabilities.decode
            && desc.capabilities.write
            && desc.capabilities.round_trip
    );

    let base = b"0123456789abcdef0123456789abcdef";
    let target = b"0123456789ABCDEF0123456789abcdef_tail";
    let bps = toolkit.create_bps_patch(base, target).unwrap();
    let detected = toolkit.detect(&bps, None);
    assert_eq!(detected.selected.as_deref(), Some("ws-patch-bps"));
    assert_eq!(
        toolkit
            .apply_patch(&bps, base, swankit::patch::ApplyOptions::default())
            .unwrap(),
        target
    );
    assert_eq!(toolkit.apply_bps_patch(&bps, base).unwrap(), target);
    // Explicit IPS-only method rejects BPS while wrong IPS bytes still report IPS magic error.
    assert!(toolkit
        .apply_ips_patch_with_limit(&bps, base, swankit::patch::ApplyOptions::default(), 4096)
        .is_err());
    assert_eq!(
        toolkit
            .apply_patch(b"wrong", base, swankit::patch::ApplyOptions::default())
            .unwrap_err()
            .to_string(),
        "IPS header is not PATCH"
    );
}

#[test]
fn gfx_tiles_and_text_tables_declare_write_edit_round_trip_capabilities() {
    let toolkit = Toolkit::new().unwrap();
    for id in [
        swankit::gfx::catalog::TILE_2BPP,
        swankit::gfx::catalog::TILE_4BPP_PLANAR,
        swankit::gfx::catalog::TILE_4BPP_PACKED,
        swankit::text::catalog::CHARACTER_MAP,
        swankit::text::catalog::TEXT_TABLE,
    ] {
        let caps = toolkit
            .catalog()
            .module(id)
            .unwrap()
            .embedded_support
            .unwrap()
            .capabilities;
        assert!(caps.parse && caps.decode && caps.edit && caps.write && caps.round_trip);
    }
    let font_caps = toolkit
        .catalog()
        .module(swankit::text::catalog::FONT_STRIP)
        .unwrap()
        .embedded_support
        .unwrap()
        .capabilities;
    assert!(
        font_caps.parse
            && font_caps.decode
            && !font_caps.write
            && !font_caps.edit
            && !font_caps.round_trip
    );
}

#[cfg(feature = "saves")]
#[test]
fn usable_backup_does_not_authorize_damaging_another_copy() {
    let mut def = save_definition_with_checksum();
    def["schema_rules"]["checksums"][0]["covered_ranges"][0]["end"] = json!(64);
    let mut backup = def["schema_rules"]["checksums"][0].clone();
    backup["name"] = json!("backup");
    backup["covered_ranges"] = json!([{"start":65,"end":128}]);
    backup["stored_offset"] = json!(64);
    def["schema_rules"]["checksums"]
        .as_array_mut()
        .unwrap()
        .push(backup);
    def["validity"]["any_record_checksum"] = json!(["hdr_xor8", "backup"]);
    let format = swankit::saves::Format::from_json(&def.to_string()).unwrap();
    let mut image = [0; 128];
    image[0] = 165;
    image[64] = 165;
    let toolkit = Toolkit::new().unwrap();
    let edit = |options| {
        toolkit.set_save_with_options(
            &format,
            &image,
            "save",
            &Default::default(),
            0,
            &json!(7),
            options,
        )
    };
    assert!(edit(swankit::SaveEditOptions {
        repair: false,
        ..Default::default()
    })
    .is_err());
    let repaired = edit(Default::default()).unwrap();
    assert_eq!(repaired[0], 165 ^ 7);
    assert_eq!(&repaired[64..], &image[64..]);
}
