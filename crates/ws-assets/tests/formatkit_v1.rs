use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::str::FromStr;
use ws_assets::{
    extract, replace_with, sha256_hex, shannon_entropy, to_formatkit_v1, verify, AssetMap,
    Charmaps, FormatkitAssetMapV1, FormatkitMappingKind, FormatkitOpaqueClass, FormatkitStatus,
    LoadedAssetMap, ReplaceInput, ReplaceOptions, Replacement, StringOrVec, FORMATKIT_SCHEMA,
};

fn build_synthetic_rom_and_map() -> (Vec<u8>, AssetMap) {
    let mut rom = vec![0u8; 4096];

    // 0x0040..0x0060: RGB444 palette (16 colors = 32 bytes)
    for i in 0..16u16 {
        let word = (i << 8) | (i << 4) | i;
        rom[0x40 + usize::from(i) * 2..0x40 + usize::from(i) * 2 + 2]
            .copy_from_slice(&word.to_le_bytes());
    }

    // 0x0100..0x0140: 2 raw 4bpp-planar tiles (64 bytes)
    for i in 0..64usize {
        rom[0x100 + i] = ((i * 7 + 3) & 0xff) as u8;
    }

    // 0x0180..0x0188: 2x2 ws-word tilemap (8 bytes)
    for (idx, word) in [0u16, 1u16, 1u16, 0u16].iter().enumerate() {
        rom[0x180 + idx * 2..0x180 + idx * 2 + 2].copy_from_slice(&word.to_le_bytes());
    }

    // 0x0200..: ws-lz-rle-7f compressed tile (32 decoded bytes, self-delimiting)
    let raw_tile: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(5)).collect();
    let compressed = ws_compress::lz_rle_7f::encode(&raw_tile).unwrap();
    rom[0x200..0x200 + compressed.len()].copy_from_slice(&compressed);

    // 0x0300..: self-delimiting text ("AB" + 0x00 terminator)
    rom[0x300..0x303].copy_from_slice(&[0x41, 0x42, 0x00]);

    // 0x0340..0x0360: PCM unsigned 8-bit audio (32 bytes)
    for i in 0..32usize {
        rom[0x340 + i] = (128u8).wrapping_add((i * 4) as u8);
    }

    // 0x0380..0x0384: pointer table (2 entries of u16 little-endian file offsets)
    rom[0x380..0x382].copy_from_slice(&(0x0100u16).to_le_bytes());
    rom[0x382..0x384].copy_from_slice(&(0x0040u16).to_le_bytes());

    // 0x03A0..0x03B0: data table (16 bytes)
    rom[0x3a0..0x3b0].copy_from_slice(&[0x10; 16]);

    // 0x03C0..0x03C8: other blob (8 bytes)
    rom[0x3c0..0x3c8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

    let sha = sha256_hex(&rom);
    let doc = json!({
        "schema": "swankit-asset-map/1",
        "rom": { "sha256": sha, "size": rom.len() },
        "charmaps": {
            "ascii": {
                "inline": {
                    "schema": "swankit-charmap/1",
                    "entries": [
                        { "bytes": "41", "text": "A" },
                        { "bytes": "42", "text": "B" }
                    ],
                    "controls": [
                        { "code": 0, "ends": true }
                    ]
                }
            }
        },
        "assets": [
            {
                "id": "pal0",
                "kind": "palette",
                "offset": "0x40",
                "length": "0x20",
                "format": { "palette_format": "rgb444", "palette_index": 0 },
                "confidence": "high",
                "evidence": { "loader": "0x00f000", "notes": "palette table" }
            },
            {
                "id": "tiles0",
                "kind": "tiles",
                "offset": "0x100",
                "length": "0x40",
                "format": { "bpp": 4, "layout": "planar", "width": 2 },
                "relations": { "palette": "pal0" },
                "confidence": "high",
                "evidence": { "loader": "0x00f010" }
            },
            {
                "id": "map0",
                "kind": "tilemap",
                "offset": "0x180",
                "length": "0x8",
                "format": { "width": 2, "height": 2, "entry": "ws-word" },
                "relations": {
                    "tiles": [{ "id": "tiles0", "at": 0 }],
                    "palettes": ["pal0"]
                }
            },
            {
                "id": "tiles_lz",
                "kind": "tiles",
                "offset": "0x200",
                "codec": "ws-lz-rle-7f",
                "format": { "bpp": 4, "layout": "planar", "width": 1 },
                "relations": { "palette": "pal0" }
            },
            {
                "id": "msg0",
                "kind": "text",
                "offset": "0x300",
                "relations": { "charmap": "ascii" }
            },
            {
                "id": "pcm0",
                "kind": "pcm",
                "offset": "0x340",
                "length": "0x20",
                "format": { "sample_rate": 12000 }
            },
            {
                "id": "ptrs0",
                "kind": "pointer-table",
                "offset": "0x380",
                "length": "0x4",
                "format": {
                    "pointer": { "width": 2, "endian": "little", "anchor": "file" },
                    "count": 2
                },
                "relations": { "targets": ["tiles0", "pal0"] }
            },
            {
                "id": "table0",
                "kind": "data-table",
                "offset": "0x3a0",
                "length": "0x10"
            },
            {
                "id": "blob0",
                "kind": "other",
                "offset": "0x3c0",
                "length": "0x8"
            }
        ]
    });

    let bytes = serde_json::to_vec(&doc).unwrap();
    let map = AssetMap::from_json(&bytes).unwrap();
    (rom, map)
}

fn assert_string_or_vec(val: &Value, label: &str) {
    match val {
        Value::String(s) => assert!(!s.is_empty(), "{label} string must be non-empty"),
        Value::Array(arr) => {
            assert!(!arr.is_empty(), "{label} array must be non-empty");
            for item in arr {
                let s = item
                    .as_str()
                    .unwrap_or_else(|| panic!("{label} item must be string"));
                assert!(!s.is_empty(), "{label} item must be non-empty");
            }
        }
        other => panic!("{label} must be string or array, got {other}"),
    }
}

/// Strictly validate a serialized `formatkit.asset-map.v1` JSON object against
/// every constraint in `asset-map-schema.json`.
fn assert_matches_asset_map_schema(val: &Value) {
    let root = val.as_object().expect("root must be object");
    let required_root: BTreeSet<&str> = ["schema", "schema_version", "kit", "media", "entries"]
        .into_iter()
        .collect();
    let allowed_root: BTreeSet<&str> = [
        "schema",
        "schema_version",
        "kit",
        "media",
        "free_space",
        "shared",
        "entries",
    ]
    .into_iter()
    .collect();
    for k in root.keys() {
        assert!(allowed_root.contains(k.as_str()), "unexpected root key {k}");
    }
    for req in &required_root {
        assert!(root.contains_key(*req), "missing required root key {req}");
    }
    assert_eq!(root["schema"].as_str(), Some("formatkit.asset-map.v1"));
    assert_eq!(root["schema_version"].as_u64(), Some(1));
    assert!(!root["kit"].as_str().unwrap().is_empty());

    let media = root["media"].as_object().expect("media must be object");
    let allowed_media: BTreeSet<&str> = ["kind", "fingerprint", "total_bytes", "file_count"]
        .into_iter()
        .collect();
    for k in media.keys() {
        assert!(
            allowed_media.contains(k.as_str()),
            "unexpected media key {k}"
        );
    }
    assert!(matches!(
        media["kind"].as_str(),
        Some("flat-rom" | "filesystem-disc" | "filesystem-rom")
    ));

    let fp = media["fingerprint"]
        .as_object()
        .expect("fingerprint must be object");
    let allowed_fp: BTreeSet<&str> = ["rom_sha256", "pvd_sha256", "main_exe_sha256"]
        .into_iter()
        .collect();
    for (k, v) in fp {
        assert!(allowed_fp.contains(k.as_str()), "unexpected fp key {k}");
        let s = v.as_str().unwrap();
        assert_eq!(s.len(), 64);
        assert!(s.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    if let Some(fs) = root.get("free_space") {
        let arr = fs.as_array().expect("free_space must be array");
        let allowed_fs: BTreeSet<&str> = ["offset", "size", "bank", "note"].into_iter().collect();
        for item in arr {
            let obj = item.as_object().expect("free_space item must be object");
            for k in obj.keys() {
                assert!(
                    allowed_fs.contains(k.as_str()),
                    "unexpected free_space key {k}"
                );
            }
            assert!(obj["offset"].as_u64().is_some());
            assert!(obj["size"].as_u64().is_some());
            if let Some(b) = obj.get("bank") {
                assert!(b.as_u64().is_some());
            }
            if let Some(n) = obj.get("note") {
                assert!(n.is_string());
            }
        }
    }

    if let Some(shared) = root.get("shared") {
        let obj = shared.as_object().expect("shared must be object");
        if let Some(cm) = obj.get("charmaps") {
            assert!(cm.is_object(), "shared.charmaps must be object");
        }
        if let Some(pals) = obj.get("palettes") {
            assert!(pals.is_object(), "shared.palettes must be object");
        }
        if let Some(screens) = obj.get("screens") {
            assert!(
                screens.is_object()
                    || screens
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_object)),
                "shared.screens must be object or array of objects"
            );
        }
    }

    let allowed_entry: BTreeSet<&str> = [
        "id",
        "path",
        "offset",
        "lba",
        "size",
        "reserved_capacity",
        "sha256",
        "status",
        "format_id",
        "entropy",
        "code_refs",
        "references",
        "mapping",
        "verified",
    ]
    .into_iter()
    .collect();
    let allowed_ref: BTreeSet<&str> = [
        "at", "width", "endian", "form", "shift", "add", "bank", "note",
    ]
    .into_iter()
    .collect();
    let entries = root["entries"].as_array().expect("entries must be array");
    for entry in entries {
        let obj = entry.as_object().expect("entry must be object");
        for k in obj.keys() {
            assert!(
                allowed_entry.contains(k.as_str()),
                "unexpected entry key {k}"
            );
        }
        assert!(!obj["id"].as_str().unwrap().is_empty());
        assert!(obj["size"].as_u64().is_some());
        if let Some(rc) = obj.get("reserved_capacity") {
            assert!(rc.as_u64().is_some());
        }
        assert!(matches!(
            obj["status"].as_str(),
            Some("identified" | "mapped" | "opaque" | "unknown")
        ));
        if let Some(sha) = obj.get("sha256") {
            let s = sha.as_str().unwrap();
            assert_eq!(s.len(), 64);
            assert!(s.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        if let Some(h) = obj.get("entropy") {
            let f = h.as_f64().unwrap();
            assert!((0.0..=8.0).contains(&f), "entropy out of range: {f}");
        }
        if let Some(refs) = obj.get("references") {
            let arr = refs.as_array().expect("references must be array");
            for r in arr {
                let robj = r.as_object().expect("reference must be object");
                for k in robj.keys() {
                    assert!(
                        allowed_ref.contains(k.as_str()),
                        "unexpected reference key {k}"
                    );
                }
                assert!(robj["at"].as_u64().is_some());
                assert!(robj["width"].as_u64().is_some_and(|w| w >= 1));
                assert!(matches!(robj["endian"].as_str(), Some("le" | "be")));
                assert!(robj["form"].as_str().is_some_and(|s| !s.is_empty()));
            }
        }
        if let Some(mapping) = obj.get("mapping") {
            let m = mapping.as_object().expect("mapping must be object");
            assert!(matches!(
                m["kind"].as_str(),
                Some(
                    "raw-image"
                        | "raw-audio"
                        | "compressed"
                        | "exe-indexed"
                        | "companion"
                        | "schema"
                        | "opaque"
                )
            ));
            if let Some(pw) = m.get("paired_with") {
                assert_string_or_vec(pw, "mapping.paired_with");
            }
            if let Some(rels) = m.get("relations") {
                let robj = rels.as_object().expect("mapping.relations must be object");
                for (rk, rv) in robj {
                    assert_string_or_vec(rv, &format!("mapping.relations.{rk}"));
                }
            }
            if let Some(oc) = m.get("opaque_class") {
                assert!(matches!(
                    oc.as_str(),
                    Some("script" | "collision" | "table" | "padding" | "bytecode" | "other")
                ));
            }
        }
    }
}

#[test]
fn round_trip_v1_to_formatkit_and_back_is_lossless() {
    let (rom, v1_map) = build_synthetic_rom_and_map();
    let v1_charmaps = Charmaps::load(&v1_map, |_| unreachable!()).unwrap();
    let v1_verify = verify(&v1_map, &v1_charmaps, &rom).unwrap();
    assert!(v1_verify.ok(), "{:?}", v1_verify.errors);
    let v1_extract = extract(&v1_map, &v1_charmaps, &rom).unwrap();
    assert_eq!(v1_extract.failures, 0);

    // Convert swankit-asset-map/1 -> formatkit.asset-map.v1
    let fk = to_formatkit_v1(&v1_map, &rom).unwrap();
    assert_eq!(fk.schema, FORMATKIT_SCHEMA);
    assert_eq!(fk.schema_version, 1);
    assert_eq!(fk.kit, "swankit");
    assert_eq!(fk.entries.len(), v1_map.assets.len());

    // Check exact schema compliance on serialized JSON
    let fk_bytes = fk.to_json().unwrap();
    let fk_json: Value = serde_json::from_slice(&fk_bytes).unwrap();
    assert_matches_asset_map_schema(&fk_json);

    // Check specific mapped fields
    let by_id = |id: &str| fk.entries.iter().find(|e| e.id == id).unwrap();
    assert_eq!(
        by_id("pal0").format_id.as_deref(),
        Some("ws.palette.rgb444")
    );
    assert_eq!(
        by_id("pal0").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::RawImage
    );
    assert_eq!(by_id("pal0").verified, Some(true));
    assert_eq!(
        by_id("pal0").code_refs.as_deref(),
        Some(&["0x00f000".to_owned()][..])
    );

    assert_eq!(
        by_id("tiles0").format_id.as_deref(),
        Some("ws.tiles.4bpp-planar")
    );
    assert_eq!(
        by_id("tiles0")
            .mapping
            .as_ref()
            .unwrap()
            .paired_with
            .as_ref(),
        Some(&StringOrVec::One("pal0".into()))
    );
    assert_eq!(
        by_id("map0").mapping.as_ref().unwrap().paired_with.as_ref(),
        Some(&StringOrVec::Many(vec!["pal0".into(), "tiles0".into()]))
    );

    assert_eq!(
        by_id("tiles_lz").format_id.as_deref(),
        Some("ws.codec.lz-rle-7f")
    );
    assert_eq!(
        by_id("tiles_lz").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::Compressed
    );
    assert!(by_id("tiles_lz").size > 0);

    assert_eq!(by_id("msg0").size, 3); // exact consumed length including 0x00 terminator
    assert_eq!(
        by_id("msg0").mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Script)
    );

    assert_eq!(by_id("pcm0").format_id.as_deref(), Some("ws.pcm.u8"));
    assert_eq!(
        by_id("pcm0").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::RawAudio
    );

    assert_eq!(
        by_id("ptrs0").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::ExeIndexed
    );

    assert_eq!(
        by_id("table0").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::Opaque
    );
    assert_eq!(
        by_id("table0").mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Table)
    );
    assert_eq!(by_id("table0").entropy, Some(0.0)); // uniform 0x10 bytes

    assert_eq!(
        by_id("blob0").mapping.as_ref().unwrap().kind,
        FormatkitMappingKind::Opaque
    );
    assert_eq!(
        by_id("blob0").mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Other)
    );
    assert_eq!(by_id("blob0").entropy, Some(3.0)); // 8 distinct bytes -> log2(8) = 3.0

    // Auto-detect via AssetMap::from_json AND FromStr
    let round_tripped = AssetMap::from_json(&fk_bytes).unwrap();
    let round_tripped_str = AssetMap::from_str(std::str::from_utf8(&fk_bytes).unwrap()).unwrap();
    assert_eq!(round_tripped, round_tripped_str);

    // Verify & extract round-tripped AssetMap -> identical outputs!
    let rt_charmaps = Charmaps::load(&round_tripped, |_| unreachable!()).unwrap();
    let rt_verify = verify(&round_tripped, &rt_charmaps, &rom).unwrap();
    assert!(rt_verify.ok(), "{:?}", rt_verify.errors);
    assert_eq!(rt_verify.mapped_bytes, v1_verify.mapped_bytes);
    assert_eq!(rt_verify.references, v1_verify.references);

    let rt_extract = extract(&round_tripped, &rt_charmaps, &rom).unwrap();
    assert_eq!(rt_extract.failures, 0);
    assert_eq!(rt_extract.files, v1_extract.files);

    // LoadedAssetMap verify and markdown
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    assert_eq!(loaded.schema(), FORMATKIT_SCHEMA);
    let loaded_report = loaded.verify(&rt_charmaps, &rom).unwrap();
    assert!(loaded_report.ok(), "{:?}", loaded_report.errors);
    let md = loaded.render_markdown();
    assert!(md.contains("| `tiles0` |"));
    assert!(md.contains("`ws.tiles.4bpp-planar`"));
    assert!(md.contains("`formatkit.asset-map.v1`"));
}

#[test]
fn formatkit_v1_rejects_unknown_fields_and_tampered_sha256() {
    let (rom, v1_map) = build_synthetic_rom_and_map();
    let mut fk = to_formatkit_v1(&v1_map, &rom).unwrap();

    // Reject unknown root field
    let mut bad_root: Value = serde_json::from_slice(&fk.to_json().unwrap()).unwrap();
    bad_root["extra_root"] = json!(true);
    assert!(FormatkitAssetMapV1::from_json(&serde_json::to_vec(&bad_root).unwrap()).is_err());

    // Reject unknown entry field
    let mut bad_entry: Value = serde_json::from_slice(&fk.to_json().unwrap()).unwrap();
    bad_entry["entries"][0]["extra_entry"] = json!(123);
    assert!(FormatkitAssetMapV1::from_json(&serde_json::to_vec(&bad_entry).unwrap()).is_err());

    // Tampered slice SHA-256 fails LoadedAssetMap::verify
    fk.entries[0].sha256 = Some("0".repeat(64));
    let tampered = LoadedAssetMap::FormatkitV1(fk.clone());
    let rt_map = tampered.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&rt_map, |_| unreachable!()).unwrap();
    let report = tampered.verify(&charmaps, &rom).unwrap();
    assert!(!report.ok());
    assert!(report
        .errors
        .iter()
        .any(|e| e.message.contains("slice SHA-256")));

    // Wrong ROM SHA-256 fails LoadedAssetMap::verify with Err
    fk.media.fingerprint.rom_sha256 = Some("f".repeat(64));
    let wrong_rom = LoadedAssetMap::FormatkitV1(fk);
    assert!(wrong_rom.verify(&charmaps, &rom).is_err());

    // Entropy bounds check
    assert_eq!(shannon_entropy(&[]), 0.0);
    assert_eq!(shannon_entropy(&[0xaa; 32]), 0.0);
    let all_bytes: Vec<u8> = (0..=255).collect();
    assert_eq!(shannon_entropy(&all_bytes), 8.0);
    assert_eq!(FormatkitStatus::Mapped.as_str(), "mapped");
}

#[test]
fn editable_map_with_free_space_shared_references_and_relations_round_trips_and_replaces() {
    let mut rom = vec![0u8; 65536];
    // Fill free space region 0x8000..0x9000 with 0xff
    rom[0x8000..0x9000].fill(0xff);

    // 0x0040..0x0060: 16-color RGB444 palette
    for i in 0..16u16 {
        let word = (i << 8) | (i << 4) | i;
        rom[0x40 + usize::from(i) * 2..0x40 + usize::from(i) * 2 + 2]
            .copy_from_slice(&word.to_le_bytes());
    }
    // 0x0100..0x0140: 2 raw 4bpp-planar tiles
    for i in 0..64usize {
        rom[0x100 + i] = ((i * 3 + 1) & 0xff) as u8;
    }
    // 0x0180..0x0188: 2x2 tilemap
    for (idx, word) in [0u16, 1u16, 1u16, 0u16].iter().enumerate() {
        rom[0x180 + idx * 2..0x180 + idx * 2 + 2].copy_from_slice(&word.to_le_bytes());
    }
    // 0x0200..0x0203: text "AB\0" + 5 bytes reserved capacity (0x0200..0x0208)
    rom[0x200..0x203].copy_from_slice(&[0x41, 0x42, 0x00]);
    // 0x0020..0x0022: u16 little-endian file pointer to msg0 (0x0200)
    rom[0x0020..0x0022].copy_from_slice(&(0x0200u16).to_le_bytes());

    let sha = sha256_hex(&rom);
    let doc = json!({
        "schema": "swankit-asset-map/1",
        "rom": { "sha256": sha, "size": rom.len() },
        "charmaps": {
            "ascii": {
                "inline": {
                    "schema": "swankit-charmap/1",
                    "entries": [
                        { "bytes": "41", "text": "A" },
                        { "bytes": "42", "text": "B" }
                    ],
                    "controls": [
                        { "code": 0, "ends": true }
                    ]
                }
            }
        },
        "palettes": {
            "mono_inline": {
                "colors": ["#ffffff", "#aaaaaa", "#555555", "#000000"],
                "evidence": "inline monochrome shades"
            }
        },
        "free_space": [
            { "offset": "0x8000", "length": "0x1000", "fill": "0xff", "note": "unused tail" }
        ],
        "screens": [
            {
                "id": "screen.title",
                "layers": [{ "tilemap": "map0", "x": 0, "y": 0 }],
                "back_color": "#000000"
            }
        ],
        "assets": [
            {
                "id": "pal0",
                "kind": "palette",
                "offset": "0x40",
                "length": "0x20",
                "format": { "palette_format": "rgb444", "palette_index": 0 }
            },
            {
                "id": "tiles0",
                "kind": "tiles",
                "offset": "0x100",
                "length": "0x40",
                "format": { "bpp": 4, "layout": "planar", "width": 2 },
                "relations": { "palette": "pal0" }
            },
            {
                "id": "map0",
                "kind": "tilemap",
                "offset": "0x180",
                "length": "0x8",
                "format": { "width": 2, "height": 2, "entry": "ws-word" },
                "relations": {
                    "tiles": [{ "id": "tiles0", "at": 0 }],
                    "palettes": ["pal0", "mono_inline"]
                }
            },
            {
                "id": "msg0",
                "kind": "text",
                "offset": "0x200",
                "reserved_capacity": "0x8",
                "relations": { "charmap": "ascii" },
                "references": [
                    {
                        "at": "0x20",
                        "width": 2,
                        "endian": "little",
                        "anchor": "file",
                        "kind": "pointer-table-entry",
                        "note": "title string pointer"
                    }
                ],
                "references_complete": true
            }
        ]
    });

    let v1_map = AssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let fk = to_formatkit_v1(&v1_map, &rom).unwrap();
    let fk_bytes = fk.to_json().unwrap();
    let fk_json: Value = serde_json::from_slice(&fk_bytes).unwrap();
    assert_matches_asset_map_schema(&fk_json);

    // Verify top-level free_space and shared fields are populated
    assert_eq!(fk.free_space.len(), 1);
    assert_eq!(fk.free_space[0].offset, 0x8000);
    assert_eq!(fk.free_space[0].size, 0x1000);
    assert_eq!(fk.free_space[0].note.as_deref(), Some("unused tail"));
    let shared = fk.shared.as_ref().expect("shared must be present");
    let shared_charmaps = shared["charmaps"].to_json();
    let shared_palettes = shared["palettes"].to_json();
    let shared_screens = shared["screens"].to_json();
    assert!(shared_charmaps.as_object().unwrap().contains_key("ascii"));
    assert!(shared_palettes
        .as_object()
        .unwrap()
        .contains_key("mono_inline"));
    assert_eq!(shared_screens.as_array().unwrap().len(), 1);

    // Verify per-entry reserved_capacity, references, multi-paired_with, and relations
    let msg0 = fk.entries.iter().find(|e| e.id == "msg0").unwrap();
    assert_eq!(msg0.reserved_capacity, Some(8));
    assert_eq!(msg0.references.len(), 1);
    assert_eq!(msg0.references[0].at, 0x20);
    assert_eq!(msg0.references[0].width, 2);
    assert_eq!(msg0.references[0].form, "linear");
    let map0 = fk.entries.iter().find(|e| e.id == "map0").unwrap();
    assert_eq!(
        map0.mapping.as_ref().unwrap().paired_with.as_ref(),
        Some(&StringOrVec::Many(vec![
            "pal0".into(),
            "mono_inline".into(),
            "tiles0".into()
        ]))
    );
    assert_eq!(
        map0.mapping.as_ref().unwrap().relations.get("palettes"),
        Some(&StringOrVec::Many(vec![
            "pal0".into(),
            "mono_inline".into()
        ]))
    );

    // Round-trip back to AssetMap and verify 100% lossless preservation
    let rt_map = AssetMap::from_json(&fk_bytes).unwrap();
    assert_eq!(rt_map.free_space, v1_map.free_space);
    assert_eq!(rt_map.charmaps, v1_map.charmaps);
    assert_eq!(rt_map.palettes, v1_map.palettes);
    assert_eq!(rt_map.screens, v1_map.screens);
    assert_eq!(
        rt_map.asset("msg0").unwrap().reserved_capacity,
        v1_map.asset("msg0").unwrap().reserved_capacity
    );
    assert_eq!(
        rt_map.asset("msg0").unwrap().references,
        v1_map.asset("msg0").unwrap().references
    );

    // Verify, extract (including screen.title!), and replace with relocation into free_space!
    let rt_charmaps = Charmaps::load(&rt_map, |_| unreachable!()).unwrap();
    let report = verify(&rt_map, &rt_charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);
    assert_eq!(report.free_bytes, 0x1000);
    assert_eq!(report.references, 1);

    let extracted = extract(&rt_map, &rt_charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    assert!(extracted
        .files
        .iter()
        .any(|(name, _)| name == "screen.title.png"));

    // Grow msg0 beyond reserved_capacity (8 bytes) -> relocates into 0x8000 free_space and patches 0x20!
    let outcome = replace_with(
        &rt_map,
        &rt_charmaps,
        &rom,
        &Replacement {
            id: "msg0".into(),
            input: ReplaceInput::Text("AABBAABBAABB".into()),
        },
        &ReplaceOptions::default(),
    )
    .unwrap();
    assert_eq!(outcome.map.asset("msg0").unwrap().offset.0, 0x8000);
    assert_eq!(
        u16::from_le_bytes([outcome.rom[0x20], outcome.rom[0x21]]),
        0x8000
    );
}

#[test]
fn new_pcm_s8_rle_77ee_and_rle_pcm_00_round_trip() {
    let mut rom = vec![0u8; 65_536];
    let pcm_s8_raw: Vec<u8> = vec![0x80, 0xc0, 0xff, 0x00, 0x01, 0x40, 0x7f, 0x00];
    rom[0x100..0x100 + pcm_s8_raw.len()].copy_from_slice(&pcm_s8_raw);

    let rle77_raw: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x00, 0x77, 0xee, 0x12, 0x34, 0x12, 0x34, 0x10, 0x00, 0x11, 0x00, 0x12,
        0x00,
    ];
    let rle77_enc = ws_compress::rle_77ee::encode(&rle77_raw).unwrap();
    rom[0x200..0x200 + rle77_enc.len()].copy_from_slice(&rle77_enc);

    let rle_pcm_raw: Vec<u8> = vec![
        0x80, 0x80, 0x80, 0x80, 0x80, 0x00, 0x7f, 0x81, 0x82, 0x00, 0x00,
    ];
    let rle_pcm_enc = ws_compress::rle_pcm_00::encode(&rle_pcm_raw).unwrap();
    rom[0x300..0x300 + rle_pcm_enc.len()].copy_from_slice(&rle_pcm_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "voice_s8",
                "offset": 0x100,
                "size": pcm_s8_raw.len(),
                "sha256": sha256_hex(&pcm_s8_raw),
                "status": "mapped",
                "format_id": "ws.pcm.s8",
                "mapping": {
                    "kind": "raw-audio",
                    "params": { "format": { "sample_rate": 12000 } },
                    "inner_format": "pcm"
                },
                "verified": true
            },
            {
                "id": "blob_rle77",
                "offset": 0x200,
                "size": rle77_enc.len(),
                "sha256": sha256_hex(&rle77_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle-77ee",
                "mapping": {
                    "kind": "compressed",
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "voice_rle_pcm",
                "offset": 0x300,
                "size": rle_pcm_enc.len(),
                "sha256": sha256_hex(&rle_pcm_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle-pcm-00",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "sample_rate": 6000 } },
                    "inner_format": "pcm"
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    // Format IDs round-trip cleanly through to_formatkit_v1.
    let roundtripped = to_formatkit_v1(&asset_map, &rom).unwrap();
    let fid = |id: &str| {
        roundtripped
            .entries
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .format_id
            .as_deref()
    };
    assert_eq!(fid("voice_s8"), Some("ws.pcm.s8"));
    assert_eq!(fid("blob_rle77"), Some("ws.codec.rle-77ee"));
    assert_eq!(fid("voice_rle_pcm"), Some("ws.codec.rle-pcm-00"));

    // Extract checks WAV output for s8 PCM and decoded bytes for both codecs.
    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let expected_s8_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::signed_pcm(&pcm_s8_raw, 12_000, pcm_s8_raw.len()).unwrap(),
    )
    .unwrap();
    let expected_rle_pcm_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::unsigned_pcm(&rle_pcm_raw, 6_000, rle_pcm_raw.len()).unwrap(),
    )
    .unwrap();
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(file_bytes("voice_s8.wav"), expected_s8_wav.as_slice());
    assert_eq!(file_bytes("blob_rle77.bin"), rle77_raw.as_slice());
    assert_eq!(
        file_bytes("voice_rle_pcm.wav"),
        expected_rle_pcm_wav.as_slice()
    );

    // In-place replacement re-encodes with rle-77ee and rle-pcm-00.
    let new_blob = vec![0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00];
    let replaced = replace_with(
        &asset_map,
        &charmaps,
        &rom,
        &Replacement {
            id: "blob_rle77".into(),
            input: ReplaceInput::Bytes(new_blob.clone()),
        },
        &ReplaceOptions::default(),
    )
    .unwrap();
    let decoded_after =
        ws_assets::decode_asset(&replaced.map, &charmaps, &replaced.rom, "blob_rle77").unwrap();
    assert_eq!(decoded_after.decoded, new_blob);
}

#[test]
fn round2_codecs_and_oversize_rle_round_trip_through_formatkit_v1() {
    let mut rom = vec![0u8; 65536];

    let cw_raw: Vec<u8> = (0..64).map(|i| ((i / 4 + i % 7) & 0xff) as u8).collect();
    let cw_enc = ws_compress::counted_word_lz::encode(&cw_raw).unwrap();
    rom[0x100..0x100 + cw_enc.len()].copy_from_slice(&cw_enc);

    let dpcm_raw: Vec<u8> = (0..80_000)
        .map(|i| (128i32 + ((i % 30) - 15)) as u8)
        .collect();
    let dpcm_enc = ws_compress::dpcm_6bit::encode(&dpcm_raw).unwrap();
    // Use a small clip inside the 64 KiB synthetic ROM and test oversize with a separate ROM below.
    let dpcm_small_raw: Vec<u8> = (0..128).map(|i| (128i32 + ((i % 20) - 10)) as u8).collect();
    let dpcm_small_enc = ws_compress::dpcm_6bit::encode(&dpcm_small_raw).unwrap();
    rom[0x200..0x200 + dpcm_small_enc.len()].copy_from_slice(&dpcm_small_enc);

    let lz11_raw: Vec<u8> = (0..96).map(|i| ((i / 5 + i % 9) & 0xff) as u8).collect();
    let lz11_enc = ws_compress::lzss_11_5::encode(&lz11_raw).unwrap();
    rom[0x400..0x400 + lz11_enc.len()].copy_from_slice(&lz11_enc);

    // ws.codec.flag16-distance11: mode=1, len=5, flags=0x0002, literal 'A', match(dist=1, len=4)
    let f16_enc = [1u8, 5, 0, 2, 0, b'A', 0, 8];
    rom[0x600..0x600 + f16_enc.len()].copy_from_slice(&f16_enc);

    let prle_raw: Vec<u8> = (0..64).map(|i| ((i * 5) & 0xff) as u8).collect();
    let prle_enc = ws_compress::planar_rle::encode(&prle_raw, 0, 2, 2, 2).unwrap();
    rom[0x700..0x700 + prle_enc.len()].copy_from_slice(&prle_enc);

    let tok_raw: Vec<u8> = (0..96).map(|i| ((i / 3 + i % 11) & 0xff) as u8).collect();
    let tok_enc = ws_compress::lzss_token_be::encode(&tok_raw).unwrap();
    rom[0x800..0x800 + tok_enc.len()].copy_from_slice(&tok_enc);

    // Oversize > 64 KiB RLE-77EE stream (96 KiB of repeated bytes compresses to ~1 KiB)
    let big_rle_raw = vec![0x5au8; 96 * 1024];
    let big_rle_enc = ws_compress::rle_77ee::encode(&big_rle_raw).unwrap();
    assert!(big_rle_enc.len() < 4096);
    rom[0x1000..0x1000 + big_rle_enc.len()].copy_from_slice(&big_rle_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "cw0",
                "offset": 0x100,
                "size": cw_enc.len(),
                "sha256": sha256_hex(&cw_enc),
                "status": "mapped",
                "format_id": "ws.codec.counted-word-lz",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "dpcm0",
                "offset": 0x200,
                "size": dpcm_small_enc.len(),
                "sha256": sha256_hex(&dpcm_small_enc),
                "status": "mapped",
                "format_id": "ws.codec.dpcm-6bit",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "sample_rate": 6000 } },
                    "inner_format": "pcm"
                },
                "verified": true
            },
            {
                "id": "lz11",
                "offset": 0x400,
                "size": lz11_enc.len(),
                "sha256": sha256_hex(&lz11_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-11-5",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "f16",
                "offset": 0x600,
                "size": f16_enc.len(),
                "sha256": sha256_hex(&f16_enc),
                "status": "mapped",
                "format_id": "ws.codec.flag16-distance11",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "prle0",
                "offset": 0x700,
                "size": prle_enc.len(),
                "sha256": sha256_hex(&prle_enc),
                "status": "mapped",
                "format_id": "ws.codec.planar-rle",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "tok0",
                "offset": 0x800,
                "size": tok_enc.len(),
                "sha256": sha256_hex(&tok_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-token-be",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "rle_big",
                "offset": 0x1000,
                "size": big_rle_enc.len(),
                "sha256": sha256_hex(&big_rle_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle-77ee",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(file_bytes("cw0.bin"), cw_raw.as_slice());
    assert_eq!(file_bytes("lz11.bin"), lz11_raw.as_slice());
    assert_eq!(file_bytes("f16.bin"), b"AAAAA");
    assert_eq!(file_bytes("prle0.bin"), prle_raw.as_slice());
    assert_eq!(file_bytes("tok0.bin"), tok_raw.as_slice());
    assert_eq!(file_bytes("rle_big.bin"), big_rle_raw.as_slice());

    let expected_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::unsigned_pcm(&dpcm_small_raw, 6_000, dpcm_small_raw.len()).unwrap(),
    )
    .unwrap();
    assert_eq!(file_bytes("dpcm0.wav"), expected_wav.as_slice());

    // Also verify > 64 KiB dpcm-6bit directly.
    let big_dec = ws_compress::dpcm_6bit::decode(&dpcm_enc, dpcm_raw.len()).unwrap();
    assert_eq!(big_dec.bytes, dpcm_raw);
}

#[test]
fn round3_codecs_round_trip_through_formatkit_v1() {
    let mut rom = vec![0u8; 65536];

    // 1. ws.codec.lzss-be-units (unit_size=16, source_width=16): 1 unit = 16x 'A'
    let beu_enc = [0u8, 1, 1, b'A', 0, 28];
    rom[0x100..0x100 + beu_enc.len()].copy_from_slice(&beu_enc);

    // 2. ws.codec.lzss-12-ext (decoded_length=5): "ABABA"
    let l12e_enc = [4u8, b'A', b'B', 1, 0x10];
    rom[0x200..0x200 + l12e_enc.len()].copy_from_slice(&l12e_enc);

    // 3. ws.codec.nibble-lzss-ring8
    let nib_raw: Vec<u8> = (0..128).map(|i| ((i / 3 + i % 13) & 0xff) as u8).collect();
    let nib_enc = ws_compress::nibble_lzss_ring8::encode(&nib_raw).unwrap();
    rom[0x300..0x300 + nib_enc.len()].copy_from_slice(&nib_enc);

    // 4. ws.codec.byte-lzss-ring8
    let byt_raw: Vec<u8> = (0..160).map(|i| ((i / 5 + i % 17) & 0xff) as u8).collect();
    let byt_enc = ws_compress::byte_lzss_ring8::encode(&byt_raw).unwrap();
    rom[0x500..0x500 + byt_enc.len()].copy_from_slice(&byt_enc);

    // 5. ws.codec.zero-rle16 (672 bytes = 42 2bpp tiles)
    let mut zrle_raw = vec![0u8; 672];
    zrle_raw[0..4].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    zrle_raw[320..324].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
    let zrle_enc = ws_compress::zero_rle16::encode(&zrle_raw).unwrap();
    rom[0x700..0x700 + zrle_enc.len()].copy_from_slice(&zrle_enc);

    // 6. ws.codec.lz-tile-7b (4 tiles = 128 bytes)
    let tile7_raw: Vec<u8> = (0..128).map(|i| ((i / 4) & 0xff) as u8).collect();
    let tile7_enc = ws_compress::lz_tile_7b::encode(&tile7_raw).unwrap();
    rom[0x900..0x900 + tile7_enc.len()].copy_from_slice(&tile7_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "beu0",
                "offset": 0x100,
                "size": beu_enc.len(),
                "sha256": sha256_hex(&beu_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-be-units",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "unit_size": 16, "source_width": 16 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "l12e0",
                "offset": 0x200,
                "size": l12e_enc.len(),
                "sha256": sha256_hex(&l12e_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-12-ext",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "decoded_length": 5 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "nib0",
                "offset": 0x300,
                "size": nib_enc.len(),
                "sha256": sha256_hex(&nib_enc),
                "status": "mapped",
                "format_id": "ws.codec.nibble-lzss-ring8",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "byt0",
                "offset": 0x500,
                "size": byt_enc.len(),
                "sha256": sha256_hex(&byt_enc),
                "status": "mapped",
                "format_id": "ws.codec.byte-lzss-ring8",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "zrle0",
                "offset": 0x700,
                "size": zrle_enc.len(),
                "sha256": sha256_hex(&zrle_enc),
                "status": "mapped",
                "format_id": "ws.codec.zero-rle16",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "tile7",
                "offset": 0x900,
                "size": tile7_enc.len(),
                "sha256": sha256_hex(&tile7_enc),
                "status": "mapped",
                "format_id": "ws.codec.lz-tile-7b",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(file_bytes("beu0.bin"), vec![b'A'; 16].as_slice());
    assert_eq!(file_bytes("l12e0.bin"), b"ABABA");
    assert_eq!(file_bytes("nib0.bin"), nib_raw.as_slice());
    assert_eq!(file_bytes("byt0.bin"), byt_raw.as_slice());
    assert_eq!(file_bytes("zrle0.bin"), zrle_raw.as_slice());
    assert_eq!(file_bytes("tile7.bin"), tile7_raw.as_slice());
}

#[test]
fn round4_and_remaining_wired_codecs_round_trip_through_formatkit_v1() {
    let mut rom = vec![0u8; 65536];

    // 1. ws-lz-command16-lsb: 2 commands, literal 'A', then distance 1 length 3 => "AAAA"
    let cmd16_enc = [0x00u8, 0x02, 0x06, b'A', 0x00, 0x10];
    rom[0x100..0x100 + cmd16_enc.len()].copy_from_slice(&cmd16_enc);

    // 2. ws-lzss-msb-distance12: "ABABA" (decoded_length=5)
    let msb12_enc = [0x20u8, b'A', b'B', 0x10, 0x00];
    rom[0x200..0x200 + msb12_enc.len()].copy_from_slice(&msb12_enc);

    // 3. ws-mask16-fill: 1 group, fill 0xee, mask 0x8001 (all fill except 14 literals)
    let mut mask16_enc = vec![1u8, 0xee, 0x01, 0x80];
    mask16_enc.extend(0u8..14);
    rom[0x300..0x300 + mask16_enc.len()].copy_from_slice(&mask16_enc);
    let mut mask16_expected: Vec<u8> = (0..7).collect();
    mask16_expected.extend_from_slice(&[0xee, 0xee]);
    mask16_expected.extend(7..14);

    // 4. ws-dpcm-4bit-nibble -> WAV export
    let dpcm4_raw: Vec<u8> = vec![
        0x80, 0x80, 0x80, 0x84, 0x8c, 0x80, 0x78, 0xc0, 0xc0, 0xc0, 0xbc, 0x80,
    ];
    let dpcm4_enc = ws_compress::dpcm_4bit_nibble::encode(&dpcm4_raw).unwrap();
    rom[0x400..0x400 + dpcm4_enc.len()].copy_from_slice(&dpcm4_enc);

    // 5. ws-lz-rle-pat
    let lrp_raw = b"AAAABBBBCCCC_pattern_pattern_01234567".to_vec();
    let lrp_enc = ws_compress::lz_rle_pat::encode(&lrp_raw).unwrap();
    rom[0x500..0x500 + lrp_enc.len()].copy_from_slice(&lrp_enc);

    // 6a. ws-lzss-bandai-g (1-plane)
    let bg1_raw = b"BandaiG_1plane_BandaiG_1plane_01234567".to_vec();
    let bg1_enc = ws_compress::lzss_bandai_g::encode(&bg1_raw).unwrap();
    rom[0x600..0x600 + bg1_enc.len()].copy_from_slice(&bg1_enc);

    // 6b. ws-lzss-bandai-g (2-plane with 2-byte prefix header)
    let bg2_raw: Vec<u8> = (0..64u8)
        .map(|i| if i % 2 == 0 { i & 7 } else { 0xc0 | (i & 3) })
        .collect();
    let mut bg2_enc = vec![0xaa, 0x55];
    bg2_enc.extend_from_slice(&ws_compress::lzss_bandai_g::encode_2plane(&bg2_raw).unwrap());
    rom[0x700..0x700 + bg2_enc.len()].copy_from_slice(&bg2_enc);

    // 7. ws-rle16-bit15
    let rle16_raw = vec![0x34, 0x12, 0x34, 0x12, 0x34, 0x12, 0x78, 0x56, 0xbc, 0x9a];
    let rle16_enc = ws_compress::rle16_bit15::encode(&rle16_raw).unwrap();
    rom[0x800..0x800 + rle16_enc.len()].copy_from_slice(&rle16_enc);

    // 8. ws-tile-xor-pack
    let mut txp_raw = vec![0u8; 32];
    txp_raw.extend((0..32u8).map(|i| if i % 4 == 0 { i + 1 } else { 0 }));
    let txp_enc = ws_compress::tile_xor_pack::encode(&txp_raw).unwrap();
    rom[0x900..0x900 + txp_enc.len()].copy_from_slice(&txp_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "cmd16",
                "offset": 0x100,
                "size": cmd16_enc.len(),
                "sha256": sha256_hex(&cmd16_enc),
                "status": "mapped",
                "format_id": "ws.codec.lz-command16-lsb",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "msb12",
                "offset": 0x200,
                "size": msb12_enc.len(),
                "sha256": sha256_hex(&msb12_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-msb-distance12",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "decoded_length": 5 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "mask16",
                "offset": 0x300,
                "size": mask16_enc.len(),
                "sha256": sha256_hex(&mask16_enc),
                "status": "mapped",
                "format_id": "ws.codec.mask16-fill",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "dpcm4",
                "offset": 0x400,
                "size": dpcm4_enc.len(),
                "sha256": sha256_hex(&dpcm4_enc),
                "status": "mapped",
                "format_id": "ws.codec.dpcm-4bit-nibble",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "sample_rate": 12000 } },
                    "inner_format": "pcm"
                },
                "verified": true
            },
            {
                "id": "lrp0",
                "offset": 0x500,
                "size": lrp_enc.len(),
                "sha256": sha256_hex(&lrp_enc),
                "status": "mapped",
                "format_id": "ws.codec.lz-rle-pat",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "decoded_length": lrp_raw.len() } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "bg1",
                "offset": 0x600,
                "size": bg1_enc.len(),
                "sha256": sha256_hex(&bg1_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-bandai-g",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "bg2",
                "offset": 0x700,
                "size": bg2_enc.len(),
                "sha256": sha256_hex(&bg2_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-bandai-g",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "planes": 2, "header_bytes": 2 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "rle16",
                "offset": 0x800,
                "size": rle16_enc.len(),
                "sha256": sha256_hex(&rle16_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle16-bit15",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "txp0",
                "offset": 0x900,
                "size": txp_enc.len(),
                "sha256": sha256_hex(&txp_enc),
                "status": "mapped",
                "format_id": "ws.codec.tile-xor-pack",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(file_bytes("cmd16.bin"), b"AAAA");
    assert_eq!(file_bytes("msb12.bin"), b"ABABA");
    assert_eq!(file_bytes("mask16.bin"), mask16_expected.as_slice());
    let expected_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::unsigned_pcm(&dpcm4_raw, 12_000, dpcm4_raw.len()).unwrap(),
    )
    .unwrap();
    assert_eq!(file_bytes("dpcm4.wav"), expected_wav.as_slice());
    assert_eq!(file_bytes("lrp0.bin"), lrp_raw.as_slice());
    assert_eq!(file_bytes("bg1.bin"), bg1_raw.as_slice());
    assert_eq!(file_bytes("bg2.bin"), bg2_raw.as_slice());
    assert_eq!(file_bytes("rle16.bin"), rle16_raw.as_slice());
    assert_eq!(file_bytes("txp0.bin"), txp_raw.as_slice());
}

#[test]
fn round5_to_7_codecs_round_trip() {
    let mut rom = vec![0u8; 65_536];

    // 1. ws.codec.lzss-11-5-direct (both zero tag and non-zero tag)
    let lz11d_raw = b"ABCDABCDABCDABCD01234567890123456789tail".to_vec();
    let lz11d_enc0 = ws_compress::lzss_11_5_direct::encode(&lz11d_raw).unwrap();
    let lz11d_enc1 = ws_compress::lzss_11_5_direct::encode_with_tag(&lz11d_raw, 0x7361).unwrap();
    rom[0x100..0x100 + lz11d_enc0.len()].copy_from_slice(&lz11d_enc0);
    rom[0x200..0x200 + lz11d_enc1.len()].copy_from_slice(&lz11d_enc1);

    // 2. ws.codec.huffman-static (both ROM tree_offset and inline tree)
    let huff_tree = vec![0u8, b'A', 1, 0, b'B', 1, 0, b'C', 0, b'D'];
    rom[0x1000..0x1000 + huff_tree.len()].copy_from_slice(&huff_tree);
    let huff_raw = b"ABACADABBAABCDDCBA".to_vec();
    let huff_enc = ws_compress::huffman_static::encode(&huff_raw, &huff_tree).unwrap();
    rom[0x300..0x300 + huff_enc.len()].copy_from_slice(&huff_enc);
    rom[0x400..0x400 + huff_enc.len()].copy_from_slice(&huff_enc);

    // 3. ws.codec.rle-lz4-cmd
    let mut rle_lz4_raw = b"PATTERN_01234567".to_vec();
    rle_lz4_raw.extend_from_slice(&[0x55; 24]);
    rle_lz4_raw.extend_from_slice(b"PATTERN_01234567");
    let rle_lz4_enc = ws_compress::rle_lz4_cmd::encode(&rle_lz4_raw).unwrap();
    rom[0x500..0x500 + rle_lz4_enc.len()].copy_from_slice(&rle_lz4_enc);

    // 4. ws.codec.word-rle-00 (carrier-bounded and explicit decoded_length)
    let wrle_words: [u16; 8] = [
        0x0123, 0x0000, 0x0000, 0x0000, 0x8042, 0x1234, 0x1234, 0x00ff,
    ];
    let mut wrle_raw = Vec::new();
    for w in wrle_words {
        wrle_raw.extend_from_slice(&w.to_le_bytes());
    }
    let wrle_enc = ws_compress::word_rle_00::encode(&wrle_raw).unwrap();
    rom[0x600..0x600 + wrle_enc.len()].copy_from_slice(&wrle_enc);
    rom[0x700..0x700 + wrle_enc.len()].copy_from_slice(&wrle_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "lz11d0",
                "offset": 0x100,
                "size": lz11d_enc0.len(),
                "sha256": sha256_hex(&lz11d_enc0),
                "status": "mapped",
                "format_id": "ws.codec.lzss-11-5-direct",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "lz11d1",
                "offset": 0x200,
                "size": lz11d_enc1.len(),
                "sha256": sha256_hex(&lz11d_enc1),
                "status": "mapped",
                "format_id": "ws.codec.lzss-11-5-direct",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "huff_rom",
                "offset": 0x300,
                "size": huff_enc.len(),
                "sha256": sha256_hex(&huff_enc),
                "status": "mapped",
                "format_id": "ws.codec.huffman-static",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_params": {
                            "tree_offset": 0x1000,
                            "tree_length": huff_tree.len(),
                            "decoded_length": huff_raw.len()
                        }
                    },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "huff_inline",
                "offset": 0x400,
                "size": huff_enc.len(),
                "sha256": sha256_hex(&huff_enc),
                "status": "mapped",
                "format_id": "ws.codec.huffman-static",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_params": {
                            "tree": huff_tree,
                            "decoded_length": huff_raw.len()
                        }
                    },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "rle_lz4",
                "offset": 0x500,
                "size": rle_lz4_enc.len(),
                "sha256": sha256_hex(&rle_lz4_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle-lz4-cmd",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "wrle_carrier",
                "offset": 0x600,
                "size": wrle_enc.len(),
                "sha256": sha256_hex(&wrle_enc),
                "status": "mapped",
                "format_id": "ws.codec.word-rle-00",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "wrle_sized",
                "offset": 0x700,
                "size": wrle_enc.len(),
                "sha256": sha256_hex(&wrle_enc),
                "status": "mapped",
                "format_id": "ws.codec.word-rle-00",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "decoded_length": wrle_raw.len() } },
                    "inner_format": "other"
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(file_bytes("lz11d0.bin"), lz11d_raw.as_slice());
    assert_eq!(file_bytes("lz11d1.bin"), lz11d_raw.as_slice());
    assert_eq!(file_bytes("huff_rom.bin"), huff_raw.as_slice());
    assert_eq!(file_bytes("huff_inline.bin"), huff_raw.as_slice());
    assert_eq!(file_bytes("rle_lz4.bin"), rle_lz4_raw.as_slice());
    assert_eq!(file_bytes("wrle_carrier.bin"), wrle_raw.as_slice());
    assert_eq!(file_bytes("wrle_sized.bin"), wrle_raw.as_slice());
}

#[test]
fn round10_codecs_and_clamped_lzss_round_trip_through_formatkit_v1() {
    let mut rom = vec![0u8; 65536];

    // 1. ws.codec.dpcm-4bit-sm (6 kHz, scale 2, WAV export without explicit sample_rate)
    let dpcm_sm_pcm: Vec<u8> = vec![128, 130, 134, 132, 126, 128, 130];
    let dpcm_sm_enc = ws_compress::dpcm_4bit_sm::encode_with_params(&dpcm_sm_pcm, 2, 2).unwrap();
    rom[0x100..0x100 + dpcm_sm_enc.len()].copy_from_slice(&dpcm_sm_enc);

    // 2. ws.codec.wave-4bit-packed (12 kHz, WAV export without explicit sample_rate)
    let wave4_pcm: Vec<u8> = vec![0x40, 0x80, 0xc0, 0x80, 0x00, 0xf0];
    let wave4_enc = ws_compress::wave_4bit_packed::encode_with_rate(&wave4_pcm, 1).unwrap();
    rom[0x200..0x200 + wave4_enc.len()].copy_from_slice(&wave4_enc);

    // 3. ws.codec.lzss-be-units with clamp_output: true (overshoot 17 > 16 clamped to 16)
    let beu_clamped = [0u8, 1, 1, b'A', 0, 29];
    rom[0x300..0x300 + beu_clamped.len()].copy_from_slice(&beu_clamped);

    // 4. ws.codec.tilemap-2bit (3x2 = 6 words)
    let tm_words: [u16; 6] = [0x0000, 0x0001, 0x0123, 0x0124, 0x0124, 0x0500];
    let mut tm_raw = Vec::new();
    for w in tm_words {
        tm_raw.extend_from_slice(&w.to_le_bytes());
    }
    let tm_enc = ws_compress::tilemap_2bit::encode(3, 2, &tm_raw).unwrap();
    rom[0x400..0x400 + tm_enc.len()].copy_from_slice(&tm_enc);

    // 5. ws.codec.lzss-12-4-msb
    let msb_raw: Vec<u8> = (0..128).map(|i| ((i / 4 + i % 7) & 0xff) as u8).collect();
    let msb_enc = ws_compress::lzss_12_4_msb::encode(&msb_raw).unwrap();
    rom[0x500..0x500 + msb_enc.len()].copy_from_slice(&msb_enc);

    // 6. ws.codec.strided-rle (4 planes and 2 planes)
    let srle4_raw: Vec<u8> = (0..64)
        .map(|i| ((i / 4 + (i % 4) * 17) & 0xff) as u8)
        .collect();
    let srle4_enc = ws_compress::strided_rle::encode(&srle4_raw, 4).unwrap();
    rom[0x700..0x700 + srle4_enc.len()].copy_from_slice(&srle4_enc);

    let srle2_raw: Vec<u8> = (0..32)
        .map(|i| if i % 2 == 0 { 0xaa } else { i as u8 })
        .collect();
    let srle2_enc = ws_compress::strided_rle::encode(&srle2_raw, 2).unwrap();
    rom[0x800..0x800 + srle2_enc.len()].copy_from_slice(&srle2_enc);

    // 7. ws.codec.dict16-rle
    let dict_raw: Vec<u8> = (0..96).map(|i| ((i / 3 + i % 11) & 0xff) as u8).collect();
    let dict_enc = ws_compress::dict16_rle::encode(&dict_raw).unwrap();
    rom[0x900..0x900 + dict_enc.len()].copy_from_slice(&dict_enc);

    // 8. ws.codec.lz44
    let lz44_raw: Vec<u8> = (0..96).map(|i| ((i / 5 + i % 4) & 0xff) as u8).collect();
    let lz44_enc = ws_compress::lz44::encode(&lz44_raw).unwrap();
    rom[0xb00..0xb00 + lz44_enc.len()].copy_from_slice(&lz44_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "dpcm_sm0",
                "offset": 0x100,
                "size": dpcm_sm_enc.len(),
                "sha256": sha256_hex(&dpcm_sm_enc),
                "status": "mapped",
                "format_id": "ws.codec.dpcm-4bit-sm",
                "mapping": { "kind": "compressed", "inner_format": "pcm" },
                "verified": true
            },
            {
                "id": "wave4_0",
                "offset": 0x200,
                "size": wave4_enc.len(),
                "sha256": sha256_hex(&wave4_enc),
                "status": "mapped",
                "format_id": "ws.codec.wave-4bit-packed",
                "mapping": { "kind": "compressed", "inner_format": "pcm" },
                "verified": true
            },
            {
                "id": "beu_clamp",
                "offset": 0x300,
                "size": beu_clamped.len(),
                "sha256": sha256_hex(&beu_clamped),
                "status": "mapped",
                "format_id": "ws.codec.lzss-be-units",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_params": {
                            "unit_size": 16,
                            "source_width": 16,
                            "clamp_output": true
                        }
                    },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "tm2b",
                "offset": 0x400,
                "size": tm_enc.len(),
                "sha256": sha256_hex(&tm_enc),
                "status": "mapped",
                "format_id": "ws.codec.tilemap-2bit",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "width": 3, "height": 2 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "lz_msb",
                "offset": 0x500,
                "size": msb_enc.len(),
                "sha256": sha256_hex(&msb_enc),
                "status": "mapped",
                "format_id": "ws.codec.lzss-12-4-msb",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "srle4",
                "offset": 0x700,
                "size": srle4_enc.len(),
                "sha256": sha256_hex(&srle4_enc),
                "status": "mapped",
                "format_id": "ws.codec.strided-rle",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "planes": 4 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "srle2",
                "offset": 0x800,
                "size": srle2_enc.len(),
                "sha256": sha256_hex(&srle2_enc),
                "status": "mapped",
                "format_id": "ws.codec.strided-rle",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "planes": 2 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "dict16",
                "offset": 0x900,
                "size": dict_enc.len(),
                "sha256": sha256_hex(&dict_enc),
                "status": "mapped",
                "format_id": "ws.codec.dict16-rle",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "lz44_0",
                "offset": 0xb00,
                "size": lz44_enc.len(),
                "sha256": sha256_hex(&lz44_enc),
                "status": "mapped",
                "format_id": "ws.codec.lz44",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "decoded_length": lz44_raw.len() } },
                    "inner_format": "other"
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };

    let expected_dpcm_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::unsigned_pcm(&dpcm_sm_pcm, 6_000, dpcm_sm_pcm.len()).unwrap(),
    )
    .unwrap();
    assert_eq!(file_bytes("dpcm_sm0.wav"), expected_dpcm_wav.as_slice());

    let expected_wave4_wav = formatkit_audio::encode_wav_pcm(
        &ws_sound::render::unsigned_pcm(&wave4_pcm, 12_000, wave4_pcm.len()).unwrap(),
    )
    .unwrap();
    assert_eq!(file_bytes("wave4_0.wav"), expected_wave4_wav.as_slice());

    assert_eq!(file_bytes("beu_clamp.bin"), vec![b'A'; 16].as_slice());
    assert_eq!(file_bytes("tm2b.bin"), tm_raw.as_slice());
    assert_eq!(file_bytes("lz_msb.bin"), msb_raw.as_slice());
    assert_eq!(file_bytes("srle4.bin"), srle4_raw.as_slice());
    assert_eq!(file_bytes("srle2.bin"), srle2_raw.as_slice());
    assert_eq!(file_bytes("dict16.bin"), dict_raw.as_slice());
    assert_eq!(file_bytes("lz44_0.bin"), lz44_raw.as_slice());
}

#[test]
fn round11_tail_codecs_round_trip_through_formatkit_v1() {
    let mut rom = vec![0u8; 65536];

    // 1. ws.codec.rle2-double-byte (single-plane, default planes=1)
    let mut rle2_1_raw = vec![0x01, 0x02, 0x02, 0x02, 0x03];
    rle2_1_raw.extend(std::iter::repeat_n(0xaa, 300));
    rle2_1_raw.push(0x55);
    let rle2_1_enc = ws_compress::rle2_double_byte::encode(&rle2_1_raw, 1).unwrap();
    rom[0x100..0x100 + rle2_1_enc.len()].copy_from_slice(&rle2_1_enc);

    // 2. ws.codec.rle2-double-byte (2-plane split-word, planes=2)
    let mut rle2_2_raw = Vec::new();
    for i in 0u16..128 {
        let w = if i < 64 { 0x0200 | (i & 0x07) } else { 0x1400 };
        rle2_2_raw.extend_from_slice(&w.to_le_bytes());
    }
    let rle2_2_enc = ws_compress::rle2_double_byte::encode(&rle2_2_raw, 2).unwrap();
    rom[0x400..0x400 + rle2_2_enc.len()].copy_from_slice(&rle2_2_enc);

    // 3. ws.codec.rle-word-7b
    let mut rw7_raw = Vec::new();
    for w in [
        0x0010u16, 0x0011, 0x0012, 0x0040, 0x0040, 0x0040, 0x0040, 0x8123,
    ] {
        rw7_raw.extend_from_slice(&w.to_le_bytes());
    }
    let rw7_enc = ws_compress::rle_word_7b::encode(&rw7_raw).unwrap();
    rom[0x700..0x700 + rw7_enc.len()].copy_from_slice(&rw7_enc);

    // 4. ws.codec.word-rle-flag (with literals, repeat, inc, dec, and odd trailing byte)
    let mut wrf_raw = Vec::new();
    for w in [
        0x0100u16, 0x0500, 0x0020, 0x0020, 0x0020, 0x0010, 0x0011, 0x0012, 0x0005, 0x0004, 0x0003,
    ] {
        wrf_raw.extend_from_slice(&w.to_le_bytes());
    }
    wrf_raw.push(0x99);
    let wrf_enc = ws_compress::word_rle_flag::encode(&wrf_raw).unwrap();
    rom[0x900..0x900 + wrf_enc.len()].copy_from_slice(&wrf_enc);

    let sha = sha256_hex(&rom);
    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "rle2_1",
                "offset": 0x100,
                "size": rle2_1_enc.len(),
                "sha256": sha256_hex(&rle2_1_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle2-double-byte",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "rle2_2",
                "offset": 0x400,
                "size": rle2_2_enc.len(),
                "sha256": sha256_hex(&rle2_2_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle2-double-byte",
                "mapping": {
                    "kind": "compressed",
                    "params": { "codec_params": { "planes": 2 } },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "rw7",
                "offset": 0x700,
                "size": rw7_enc.len(),
                "sha256": sha256_hex(&rw7_enc),
                "status": "mapped",
                "format_id": "ws.codec.rle-word-7b",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            },
            {
                "id": "wrf",
                "offset": 0x900,
                "size": wrf_enc.len(),
                "sha256": sha256_hex(&wrf_enc),
                "status": "mapped",
                "format_id": "ws.codec.word-rle-flag",
                "mapping": { "kind": "compressed", "inner_format": "other" },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let file_bytes = |name: &str| -> &[u8] {
        extracted
            .files
            .iter()
            .find_map(|(n, f)| match (n == name, f) {
                (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(file_bytes("rle2_1.bin"), rle2_1_raw.as_slice());
    assert_eq!(file_bytes("rle2_2.bin"), rle2_2_raw.as_slice());
    assert_eq!(file_bytes("rw7.bin"), rw7_raw.as_slice());
    assert_eq!(file_bytes("wrf.bin"), wrf_raw.as_slice());
}

#[test]
fn round2_to_round11_encode_payload_round_trip_and_param_validation() {
    use ws_assets::{decode_asset, encode_payload};

    let huff_tree: Vec<u8> = vec![0, b'A', 1, 0, b'B', 1, 0, b'C', 0, b'D'];
    let make_asset =
        |id: &str, codec: &str, format: serde_json::Value, codec_params: serde_json::Value| {
            let mut obj = serde_json::json!({
                "id": id,
                "kind": "other",
                "offset": 0,
                "length": 1,
                "codec": codec,
                "format": format,
                "codec_params": codec_params,
            });
            if codec == "ws-dpcm-4bit-sm"
                || codec == "ws-wave-4bit-packed"
                || codec == "ws-dpcm-6bit"
                || codec == "ws-dpcm-4bit-nibble"
            {
                obj["kind"] = serde_json::json!("pcm");
            }
            obj
        };

    // Lossless Round 2-11 codecs: encode_payload -> decode_asset must round-trip exact bytes.
    let lossless_cases: Vec<(serde_json::Value, Vec<u8>)> = vec![
        (
            make_asset(
                "cw",
                "ws-counted-word-lz",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            (0..64u8).map(|i| i / 3).collect(),
        ),
        (
            make_asset(
                "l115",
                "ws-lzss-11-5",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"ABABABAB_01234567_ABABABAB".to_vec(),
        ),
        (
            make_asset(
                "prle",
                "ws-planar-rle",
                serde_json::json!({ "bpp": 4, "width": 2, "height": 1 }),
                serde_json::json!({}),
            ),
            vec![0x3c; 64],
        ),
        (
            make_asset(
                "ltbe",
                "ws-lzss-token-be",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"HELLO_HELLO_HELLO_WORLD".to_vec(),
        ),
        (
            make_asset(
                "nlz",
                "ws-nibble-lzss-ring8",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"AABBCCAABBCC1234".to_vec(),
        ),
        (
            make_asset(
                "blz",
                "ws-byte-lzss-ring8",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"XYZXYZXYZXYZ1234".to_vec(),
        ),
        (
            make_asset(
                "zr16",
                "ws-zero-rle16",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0, 0, 0, 0, 1, 2, 0, 0],
        ),
        (
            make_asset(
                "lt7b",
                "ws-lz-tile-7b",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0x55; 64],
        ),
        (
            make_asset(
                "lrp",
                "ws-lz-rle-pat",
                serde_json::json!({}),
                serde_json::json!({ "decoded_length": 24 }),
            ),
            b"AAAABBBBCCCCAAAABBBBCCCC".to_vec(),
        ),
        (
            make_asset(
                "lbg1",
                "ws-lzss-bandai-g",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"BAND_BAND_01234567_BAND".to_vec(),
        ),
        (
            make_asset(
                "lbg2",
                "ws-lzss-bandai-g",
                serde_json::json!({}),
                serde_json::json!({ "planes": 2 }),
            ),
            (0..64u8).collect(),
        ),
        (
            make_asset(
                "r16b",
                "ws-rle16-bit15",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![1, 2, 1, 2, 1, 2, 3, 4],
        ),
        (
            make_asset(
                "txp",
                "ws-tile-xor-pack",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0xaa; 64],
        ),
        (
            make_asset(
                "l115d",
                "ws-lzss-11-5-direct",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"DIRECT_DIRECT_DIRECT".to_vec(),
        ),
        (
            make_asset(
                "huff",
                "ws-huffman-static",
                serde_json::json!({}),
                serde_json::json!({ "tree": huff_tree, "decoded_length": 12 }),
            ),
            b"ABACADABBAAB".to_vec(),
        ),
        (
            make_asset(
                "rlz4",
                "ws-rle-lz4-cmd",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"HEADER_0123_HEADER_0123".to_vec(),
        ),
        (
            make_asset(
                "wr00",
                "ws-word-rle-00",
                serde_json::json!({}),
                serde_json::json!({ "decoded_length": 12 }),
            ),
            vec![1, 2, 1, 2, 1, 2, 3, 4, 5, 6, 7, 8],
        ),
        (
            make_asset(
                "tm2",
                "ws-tilemap-2bit",
                serde_json::json!({ "width": 4, "height": 2 }),
                serde_json::json!({}),
            ),
            vec![
                0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x03, 0x00, 0x02, 0x00, 0x01, 0x00,
                0x00, 0x00,
            ],
        ),
        (
            make_asset(
                "l124",
                "ws-lzss-12-4-msb",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"MSB_MSB_MSB_01234567".to_vec(),
        ),
        (
            make_asset(
                "srle",
                "ws-strided-rle",
                serde_json::json!({}),
                serde_json::json!({ "planes": 4 }),
            ),
            (0..64u8).map(|i| i & 3).collect(),
        ),
        (
            make_asset(
                "d16",
                "ws-dict16-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"DICT_DICT_000011112222".to_vec(),
        ),
        (
            make_asset(
                "lz44",
                "ws-lz44",
                serde_json::json!({}),
                serde_json::json!({ "decoded_length": 16 }),
            ),
            b"01230123ABCDABCD".to_vec(),
        ),
        (
            make_asset(
                "rle2",
                "ws-rle2-double-byte",
                serde_json::json!({}),
                serde_json::json!({ "planes": 2 }),
            ),
            vec![1, 2, 1, 2, 1, 2, 3, 4],
        ),
        (
            make_asset(
                "rw7",
                "ws-rle-word-7b",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0x10, 0x20, 0x10, 0x20, 0x30, 0x40],
        ),
        (
            make_asset(
                "wrf",
                "ws-word-rle-flag",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0x01, 0x02, 0x02, 0x02, 0x03, 0x02, 0x99],
        ),
        (
            make_asset(
                "neg12",
                "ws-lzss-u8-neg12-zero",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"ABCDABCDABCD0123456789ABCDABCD".to_vec(),
        ),
        (
            make_asset(
                "var8",
                "ws-lz77-var8-msb",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"0123456701234567ABCDEFGHABCDEFGH".to_vec(),
        ),
        (
            make_asset(
                "bit8",
                "ws-lz-bit8-msb",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"BIT8_BIT8_BIT8_0123456789".to_vec(),
        ),
        (
            make_asset(
                "cmd16",
                "ws-lz16-cmd-neg16",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"CMD16_CMD16_CMD16_0123456789".to_vec(),
        ),
        (
            make_asset(
                "ring16",
                "ws-lzss-ring16",
                serde_json::json!({}),
                serde_json::json!({ "decoded_length": 24 }),
            ),
            b"\x00\x00\x00\x00ABCDABCD01230123ABCD".to_vec(),
        ),
        (
            make_asset(
                "cmd8d12",
                "ws-lz-cmd8-d12-zero",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"CMD8D12_CMD8D12_00000000000012345678".to_vec(),
        ),
        (
            make_asset(
                "nibeg1",
                "ws-nibble-eg1-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0x00, 0x00, 0x11, 0x12, 0x22, 0x23, 0xff, 0xff, 0xaa, 0x55],
        ),
        (
            make_asset(
                "t2x2",
                "ws-tile-2x2-bits",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![
                0x00, 0x77, 0x35, 0x12, 0x00, 0x77, 0x53, 0x34, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
                0x77, 0x88,
            ],
        ),
        (
            make_asset(
                "mp24",
                "ws-map-pair24-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            (0u16..256)
                .flat_map(|i| ((i * 3) & 0x03ff).to_le_bytes())
                .collect(),
        ),
        (
            make_asset(
                "mw16",
                "ws-map-word16-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            (0u16..256)
                .flat_map(|i| ((i / 4) & 0x03ff).to_le_bytes())
                .collect(),
        ),
        (
            make_asset(
                "tmwrle",
                "ws-tilemap-word-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![
                0x63, 0xc0, 0x05, 0x00, 0x05, 0x00, 0x05, 0x00, 0x0a, 0x00, 0x0b, 0x00, 0x0c, 0x00,
                0x0d, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x02, 0x00, 0x03, 0x00, 0x04, 0x00,
            ],
        ),
        (
            make_asset(
                "u16lri",
                "ws-unary16-lz-rle-inc",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0x10, 0x11, 0x12,
                0x13, 0x42,
            ],
        ),
        (
            make_asset(
                "nibwrle",
                "ws-nibble-word-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![
                0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x34, 0x12, 0x34, 0x12,
                0x05, 0x00, 0xaa, 0xaa, 0xbc, 0x0a, 0xc0, 0xab, 0xef, 0x9d,
            ],
        ),
        (
            make_asset(
                "maprowrle",
                "ws-map-row-rle",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![4, 0, 3, 0, 1, 1, 1, 1, 2, 3, 4, 5, 1, 1, 1, 1],
        ),
        (
            make_asset(
                "rlebit7ff",
                "ws-rle-bit7-ff",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            vec![0x00, 0x00, 0x00, 0x00, 0x11, 0x22, 0x33, 0xff, 0xff, 0xff],
        ),
        (
            make_asset(
                "lzsstokmsb11",
                "ws-lzss-token-be-msb11",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            b"ABCDABCDABCD0123456789ABCDABCD".to_vec(),
        ),
        (
            make_asset(
                "planarrle16",
                "ws-planar-rle-len16",
                serde_json::json!({}),
                serde_json::json!({}),
            ),
            (0..32u8).map(|i| i.wrapping_mul(7)).collect(),
        ),
        (
            make_asset(
                "huff256",
                "ws-huffman-lsb-table256",
                serde_json::json!({}),
                serde_json::json!({
                    "dict": (0u16..256).flat_map(|s| [s as u8, (s >> 8) as u8, 8u8]).collect::<Vec<u8>>()
                }),
            ),
            vec![0x01, 0x02, 0xd0, 0xff, 0xf6, 0x42, 0xff],
        ),
        (
            make_asset(
                "rowdict",
                "ws-rowdict-rle",
                serde_json::json!({}),
                serde_json::json!({
                    "dict": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                    "decoded_length": 20
                }),
            ),
            vec![
                1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
            ],
        ),
        (
            make_asset(
                "tiledict",
                "ws-tiledict-rle",
                serde_json::json!({}),
                serde_json::json!({
                    "dict": (0u8..128).collect::<Vec<u8>>(),
                    "decoded_length": 128
                }),
            ),
            (0u8..128).collect::<Vec<u8>>(),
        ),
    ];

    for (asset_json, payload) in lossless_cases {
        let mut rom = vec![0u8; 4096];
        let dummy_doc = serde_json::json!({
            "schema": ws_assets::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha256_hex(&rom) },
            "assets": [asset_json],
        });
        let map = ws_assets::AssetMap::from_json(dummy_doc.to_string().as_bytes()).unwrap();
        let asset = &map.assets[0];
        let enc = encode_payload(asset, &payload).unwrap_or_else(|e| panic!("{}: {e}", asset.id));
        rom[..enc.len()].copy_from_slice(&enc);

        let mut asset_with_len = asset_json.clone();
        asset_with_len["length"] = serde_json::json!(enc.len());
        let doc2 = serde_json::json!({
            "schema": ws_assets::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha256_hex(&rom) },
            "assets": [asset_with_len],
        });
        let map2 = ws_assets::AssetMap::from_json(doc2.to_string().as_bytes()).unwrap();
        let stored = decode_asset(&map2, &Charmaps::default(), &rom, &asset.id)
            .unwrap_or_else(|e| panic!("decode {}: {e}", asset.id));
        assert_eq!(
            stored.decoded, payload,
            "round-trip mismatch for {}",
            asset.id
        );
    }

    // Validate decoded_length mismatch rejection for HuffmanStatic, WordRle00, and Lz44.
    for (codec, params) in [
        (
            "ws-huffman-static",
            serde_json::json!({ "tree": huff_tree, "decoded_length": 10 }),
        ),
        (
            "ws-word-rle-00",
            serde_json::json!({ "decoded_length": 10 }),
        ),
        ("ws-lz44", serde_json::json!({ "decoded_length": 10 })),
        (
            "ws-lzss-ring16",
            serde_json::json!({ "decoded_length": 10 }),
        ),
    ] {
        let rom = vec![0u8; 64];
        let doc = serde_json::json!({
            "schema": ws_assets::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha256_hex(&rom) },
            "assets": [make_asset("chk", codec, serde_json::json!({}), params)],
        });
        let map = ws_assets::AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        assert!(
            encode_payload(&map.assets[0], b"AAAA").is_err(),
            "{codec} should reject mismatched decoded_length"
        );
    }

    // Validate Dpcm4bitSm and Wave4bitPacked honor asset.format.sample_rate and reject invalid rates.
    for (codec, pcm, expected_fn) in [
        (
            "ws-dpcm-4bit-sm",
            vec![0x80u8, 0x86, 0x83, 0x89, 0x80],
            ws_compress::dpcm_4bit_sm::header_sample_rate as fn(&[u8]) -> Option<u32>,
        ),
        (
            "ws-wave-4bit-packed",
            vec![0x80u8, 0x90, 0xa0, 0xb0],
            ws_compress::wave_4bit_packed::header_sample_rate as fn(&[u8]) -> Option<u32>,
        ),
    ] {
        for rate in [3_000u32, 4_000, 6_000, 12_000] {
            let rom = vec![0u8; 64];
            let doc = serde_json::json!({
                "schema": ws_assets::SCHEMA,
                "rom": { "size": rom.len(), "sha256": sha256_hex(&rom) },
                "assets": [make_asset("aud", codec, serde_json::json!({ "sample_rate": rate }), serde_json::json!({}))],
            });
            let map = ws_assets::AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
            let enc = encode_payload(&map.assets[0], &pcm).unwrap();
            assert_eq!(expected_fn(&enc), Some(rate), "{codec} rate {rate}");
        }
        let rom = vec![0u8; 64];
        let doc = serde_json::json!({
            "schema": ws_assets::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha256_hex(&rom) },
            "assets": [make_asset("aud", codec, serde_json::json!({ "sample_rate": 8000 }), serde_json::json!({}))],
        });
        let map = ws_assets::AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        assert!(encode_payload(&map.assets[0], &pcm).is_err());
    }
}

#[test]
fn formatkit_v1_script_sjis_verify_extract_replace_and_reject_garbage() {
    use formatkit_core::text::encode_cp932;
    use ws_assets::{replace, ReplaceInput, Replacement};

    let mut script_blob = Vec::new();
    script_blob.extend_from_slice(&[0x02, 0x10]);
    script_blob.extend_from_slice(&encode_cp932("ようこそ！").unwrap());
    script_blob.extend_from_slice(&[0x0D, 0x0A]);
    script_blob.extend_from_slice(&encode_cp932("ぼうけんのはじまり").unwrap());
    script_blob.extend_from_slice(&[0x00, 0x00]);

    let mut rom = vec![0xffu8; 65536];
    let script_off = 0x200usize;
    rom[script_off..script_off + script_blob.len()].copy_from_slice(&script_blob);

    // Put a repeated VRAM-fill garbage slice at 0x400 to test verify rejection.
    let garbage_off = 0x400usize;
    let mut garbage = Vec::new();
    for _ in 0..64 {
        garbage.extend_from_slice(&[0x82, 0xD9]);
    }
    rom[garbage_off..garbage_off + garbage.len()].copy_from_slice(&garbage);

    // Fix ROM footer checksum.
    let _ = ws_assets::fix_checksum(&mut rom).unwrap();

    let fk_doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "script.dialogue",
                "offset": script_off,
                "size": script_blob.len(),
                "sha256": sha256_hex(&script_blob),
                "status": "mapped",
                "format_id": "ws.text.script-sjis",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "script",
                    "params": {
                        "line_break": "0d 0a",
                        "terminators": ["00 00"],
                        "min_run": 4
                    }
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&fk_doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let asset_map = loaded.to_asset_map().unwrap();
    let charmaps = Charmaps::load(&asset_map, |_| unreachable!()).unwrap();

    // 1. Verify passes cleanly.
    let report = loaded.verify(&charmaps, &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);

    // 2. Round-trip back to formatkit v1 preserves ws.text.script-sjis.
    let round_tripped = to_formatkit_v1(&asset_map, &rom).unwrap();
    assert_eq!(
        round_tripped.entries[0].format_id.as_deref(),
        Some("ws.text.script-sjis")
    );

    // 3. Extract produces readable Japanese UTF-8 text with <0xXX> control tokens.
    let extracted = extract(&asset_map, &charmaps, &rom).unwrap();
    assert_eq!(extracted.failures, 0);
    let txt_bytes = extracted
        .files
        .iter()
        .find_map(|(name, f)| match (name == "script.dialogue.txt", f) {
            (true, ws_assets::ExtractedFile::Bytes(b)) => Some(b.as_slice()),
            _ => None,
        })
        .expect("script.dialogue.txt");
    let txt = std::str::from_utf8(txt_bytes).unwrap();
    assert_eq!(
        txt,
        "<0x02><0x10>ようこそ！\nぼうけんのはじまり<0x00><0x00>\n"
    );

    // 4. Unchanged replace reproduces exact bytes.
    let unchanged_text = txt.strip_suffix('\n').unwrap().to_owned();
    let same = replace(
        &asset_map,
        &charmaps,
        &rom,
        &Replacement {
            id: "script.dialogue".into(),
            input: ReplaceInput::Text(unchanged_text.clone()),
        },
    )
    .unwrap();
    assert_eq!(
        &same.rom[script_off..script_off + script_blob.len()],
        script_blob.as_slice()
    );

    // 5. Edited replace (same byte length) patches Japanese text while preserving opcodes.
    let edited_text = unchanged_text.replace("ようこそ！", "ありがとう");
    let edited = replace(
        &asset_map,
        &charmaps,
        &rom,
        &Replacement {
            id: "script.dialogue".into(),
            input: ReplaceInput::Text(edited_text),
        },
    )
    .unwrap();
    let mut expected_bytes = Vec::new();
    expected_bytes.extend_from_slice(&[0x02, 0x10]);
    expected_bytes.extend_from_slice(&encode_cp932("ありがとう").unwrap());
    expected_bytes.extend_from_slice(&[0x0D, 0x0A]);
    expected_bytes.extend_from_slice(&encode_cp932("ぼうけんのはじまり").unwrap());
    expected_bytes.extend_from_slice(&[0x00, 0x00]);
    assert_eq!(
        &edited.rom[script_off..script_off + expected_bytes.len()],
        expected_bytes.as_slice()
    );

    // 6. Garbage binary marked as ws.text.script-sjis MUST fail verify!
    let bad_doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "bad.garbage",
                "offset": garbage_off,
                "size": garbage.len(),
                "sha256": sha256_hex(&garbage),
                "status": "mapped",
                "format_id": "ws.text.script-sjis",
                "mapping": { "kind": "opaque", "opaque_class": "script" }
            }
        ]
    });
    let bad_loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&bad_doc).unwrap()).unwrap();
    let bad_map = bad_loaded.to_asset_map().unwrap();
    let bad_cm = Charmaps::load(&bad_map, |_| unreachable!()).unwrap();
    let bad_report = bad_loaded.verify(&bad_cm, &rom).unwrap();
    assert!(
        !bad_report.ok(),
        "garbage binary must fail ws.text.script-sjis verify"
    );
}

#[test]
fn formatkit_v1_rgb444_4color_palette_verify_extract_tiles_and_replace() {
    use ws_assets::{extract, replace, ExtractedFile, ReplaceInput, Replacement};

    // 24 palettes x 8 bytes = 192 bytes (> 16 hardware slots, testing uncapped table size).
    let mut pal_bytes = Vec::with_capacity(24 * 8);
    for p in 0..24u16 {
        // Set reserved high nibble 0xA000 on palette 20 color 1 to verify preservation.
        let hi = if p == 20 { 0xa000 } else { 0x0000 };
        let c0 = 0x0000u16;
        let c1 = hi | 0x0f00u16; // pure red
        let c2 = 0x00f0u16; // pure green
        let c3 = 0x000fu16; // pure blue
        for w in [c0, c1, c2, c3] {
            pal_bytes.extend_from_slice(&w.to_le_bytes());
        }
    }

    // One 2bpp tile (16 bytes): row 0 all index 1 (bp0=0xFF, bp1=0x00), rest index 0.
    let mut tile_bytes = vec![0u8; 16];
    tile_bytes[0] = 0xff;

    let mut rom = vec![0xffu8; 65536];
    let pal_off = 0x200usize;
    let tile_off = 0x400usize;
    rom[pal_off..pal_off + pal_bytes.len()].copy_from_slice(&pal_bytes);
    rom[tile_off..tile_off + tile_bytes.len()].copy_from_slice(&tile_bytes);
    let _ = ws_assets::fix_checksum(&mut rom).unwrap();

    let fk_doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "pal.table",
                "offset": pal_off,
                "size": pal_bytes.len(),
                "sha256": sha256_hex(&pal_bytes),
                "status": "mapped",
                "format_id": "ws.palette.rgb444-4color",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "tiles.2bpp",
                "offset": tile_off,
                "size": tile_bytes.len(),
                "sha256": sha256_hex(&tile_bytes),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.table" },
                    "params": {
                        "palette_index": 20,
                        "width": 1
                    }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&fk_doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();
    let report = loaded.verify(&cm, &rom).unwrap();
    assert!(report.ok(), "verify failed: {:?}", report.errors);

    // FormatKit round-trip preserves format_id ws.palette.rgb444-4color.
    let exported = ws_assets::to_formatkit_v1(&map, &rom).unwrap();
    assert_eq!(
        exported.entries[0].format_id.as_deref(),
        Some("ws.palette.rgb444-4color")
    );

    // Extract renders 4-color-wide swatch (32 x 24*8) and 2bpp tile using palette 20.
    let extracted = extract(&map, &cm, &rom).unwrap();
    let pal_img = extracted
        .files
        .iter()
        .find_map(|(k, v)| match (k.as_str(), v) {
            ("pal.table.png", ExtractedFile::Image(img)) => Some(img.clone()),
            _ => None,
        })
        .expect("expected image for pal.table");
    assert_eq!(pal_img.width, 32);
    assert_eq!(pal_img.height, 24 * 8);
    // Check palette 20 color 1 (x=12, y=20*8+4) is red [255, 0, 0, 255].
    let at = ((20 * 8 + 4) * 32 + 12) * 4;
    assert_eq!(&pal_img.rgba[at..at + 4], &[255, 0, 0, 255]);

    // Check tile row 0 pixel 0 uses palette 20 color 1 (red).
    let tile_img = extracted
        .files
        .iter()
        .find_map(|(k, v)| match (k.as_str(), v) {
            ("tiles.2bpp.png", ExtractedFile::Image(img)) => Some(img),
            _ => None,
        })
        .expect("expected image for tiles.2bpp");
    assert_eq!(&tile_img.rgba[0..4], &[255, 0, 0, 255]);

    // Replace palette 20 color 1 with yellow [255, 255, 0, 255] -> 0x0FF0, preserving high nibble 0xA000 -> 0xAFF0.
    let mut edited_img = pal_img;
    for dy in 0..8 {
        for dx in 0..8 {
            let p = ((20 * 8 + dy) * 32 + (8 + dx)) * 4;
            edited_img.rgba[p..p + 4].copy_from_slice(&[255, 255, 0, 255]);
        }
    }
    let edited = replace(
        &map,
        &cm,
        &rom,
        &Replacement {
            id: "pal.table".into(),
            input: ReplaceInput::Image(edited_img),
        },
    )
    .unwrap();
    let word_off = pal_off + 20 * 8 + 2;
    assert_eq!(
        u16::from_le_bytes([edited.rom[word_off], edited.rom[word_off + 1]]),
        0xaff0
    );

    // Non-multiple-of-8 length must fail verify.
    let mut bad_doc = fk_doc;
    bad_doc["entries"][0]["size"] = serde_json::json!(12);
    bad_doc["entries"][0]["sha256"] = serde_json::json!(sha256_hex(&pal_bytes[..12]));
    bad_doc["entries"].as_array_mut().unwrap().truncate(1);
    let bad_loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&bad_doc).unwrap()).unwrap();
    let bad_map = bad_loaded.to_asset_map().unwrap();
    let bad_cm = Charmaps::load(&bad_map, |_| unreachable!()).unwrap();
    let bad_report = bad_loaded.verify(&bad_cm, &rom).unwrap();
    assert!(
        !bad_report.ok(),
        "12-byte rgb444-4color palette must fail verify"
    );
}

#[test]
fn verify_enforces_p0_palette_and_free_space_gates() {
    let mut rom = vec![0xffu8; 65536];
    // 0x0200..0x0220: valid 32B rgb444 palette (1 sub-palette)
    for i in 0..16u16 {
        let w = (i << 8) | (i << 4) | i;
        rom[0x200 + usize::from(i) * 2..0x200 + usize::from(i) * 2 + 2]
            .copy_from_slice(&w.to_le_bytes());
    }
    // 0x0240..0x0280: valid 64B rgb444 palette (32 words) with 1 bad word (3.125% <= 5%)
    for i in 0..32u16 {
        let w: u16 = if i == 0 { 0x1000 } else { 0x0123 };
        rom[0x240 + usize::from(i) * 2..0x240 + usize::from(i) * 2 + 2]
            .copy_from_slice(&w.to_le_bytes());
    }
    // 0x0280..0x02a0: corrupted 32B rgb444 palette (1/16 = 6.25% > 5% bad)
    for i in 0..16u16 {
        let w: u16 = if i == 3 { 0x2000 } else { 0x0456 };
        rom[0x280 + usize::from(i) * 2..0x280 + usize::from(i) * 2 + 2]
            .copy_from_slice(&w.to_le_bytes());
    }
    // 0x02c0..0x02d0: valid 16B rgb444-4color palette (2 sub-palettes)
    for i in 0..8u16 {
        let w = 0x0123u16;
        rom[0x2c0 + usize::from(i) * 2..0x2c0 + usize::from(i) * 2 + 2]
            .copy_from_slice(&w.to_le_bytes());
    }
    // 0x02e0..0x02e2: valid 2B mono-lut palette (nibbles <= 7)
    rom[0x2e0..0x2e2].copy_from_slice(&[0x70, 0x35]);
    // 0x02f0..0x02f2: invalid 2B mono-lut palette (nibble 8 > 7)
    rom[0x2f0..0x2f2].copy_from_slice(&[0x80, 0x35]);
    // 0x0300..0x0320: 1 4bpp tile (32B)
    rom[0x300..0x320].fill(0x55);
    // 0x0340..0x0350: 1 2bpp tile (16B)
    rom[0x340..0x350].fill(0xaa);
    // 0x0400..0x0410: data table (non-palette)
    rom[0x400..0x410].fill(0x22);
    // 0x1000..0x1100: uniform 0x11 free_space
    rom[0x1000..0x1100].fill(0x11);
    // 0x1200..0x1300: non-uniform free_space (one dirty byte)
    rom[0x1200..0x1300].fill(0xff);
    rom[0x1234] = 0x00;

    let _ = ws_assets::fix_checksum(&mut rom).unwrap();
    let rom_sha = sha256_hex(&rom);

    let run_verify = |entries: serde_json::Value, free_space: serde_json::Value| {
        let doc = serde_json::json!({
            "schema": FORMATKIT_SCHEMA,
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": rom_sha },
                "total_bytes": rom.len()
            },
            "free_space": free_space,
            "entries": entries
        });
        let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
        let map = loaded.to_asset_map().unwrap();
        let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();
        loaded.verify(&cm, &rom).unwrap()
    };

    // Baseline valid map passes all P0 rules (including 3.125% hi_nibble <= 5% and uniform 0x11 free_space).
    let ok_report = run_verify(
        serde_json::json!([
            {
                "id": "pal.rgb32",
                "offset": 0x200,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "pal.rgb64",
                "offset": 0x240,
                "size": 64,
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "pal.4c",
                "offset": 0x2c0,
                "size": 16,
                "status": "mapped",
                "format_id": "ws.palette.rgb444-4color",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "pal.mono",
                "offset": 0x2e0,
                "size": 2,
                "status": "mapped",
                "format_id": "ws.palette.mono-lut",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "tiles.4bpp",
                "offset": 0x300,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.rgb32" },
                    "params": { "palette_index": 0 }
                }
            },
            {
                "id": "tiles.2bpp",
                "offset": 0x340,
                "size": 16,
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.4c" },
                    "params": { "palette_index": 1 }
                }
            }
        ]),
        serde_json::json!([{ "offset": 0x1000, "size": 0x100 }]),
    );
    assert!(
        ok_report.ok(),
        "valid baseline failed: {:?}",
        ok_report.errors
    );

    // P0-A1: dangling relations.palette pointing to inline_palettes only (not in entries).
    let p0a_inline = run_verify(
        serde_json::json!([
            {
                "id": "tiles.dangling",
                "offset": 0x300,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": {
                        "inline_palettes": {
                            "preview": { "colors": ["#000000", "#ffffff"] }
                        },
                        "relations": { "palette": "preview" }
                    }
                }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0a_inline
            .errors
            .iter()
            .any(|e| e.id == "tiles.dangling" && e.message.contains("dangling relations.palette")),
        "expected P0-A dangling inline palette error, got: {:?}",
        p0a_inline.errors
    );

    // P0-A2: relations.palette pointing to a non-palette entry.
    let p0a_non_pal = run_verify(
        serde_json::json!([
            {
                "id": "tbl.not_a_pal",
                "offset": 0x400,
                "size": 16,
                "status": "mapped",
                "format_id": "ws.data.table",
                "mapping": { "kind": "opaque" }
            },
            {
                "id": "tiles.wrong_target",
                "offset": 0x300,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "tbl.not_a_pal" }
                }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0a_non_pal
            .errors
            .iter()
            .any(|e| e.id == "tiles.wrong_target" && e.message.contains("expected palette")),
        "expected P0-A non-palette target error, got: {:?}",
        p0a_non_pal.errors
    );

    // P0-B: palette_index >= n_sub (even when palette declares hardware palette_index = 1).
    let p0b_oob = run_verify(
        serde_json::json!([
            {
                "id": "pal.single",
                "offset": 0x200,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "palette_format": "rgb444", "palette_index": 1 } }
                }
            },
            {
                "id": "tiles.oob",
                "offset": 0x300,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.single" },
                    "params": { "palette_index": 1 }
                }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0b_oob
            .errors
            .iter()
            .any(|e| e.id == "tiles.oob" && e.message.contains("out of bounds")),
        "expected P0-B OOB palette_index error, got: {:?}",
        p0b_oob.errors
    );

    // P0-C: corrupted rgb444 palette (> 5% non-zero high nibble).
    let p0c_corrupt = run_verify(
        serde_json::json!([
            {
                "id": "pal.bad_hi",
                "offset": 0x280,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": { "kind": "raw-image" }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0c_corrupt
            .errors
            .iter()
            .any(|e| e.id == "pal.bad_hi" && e.message.contains("corrupted rgb444")),
        "expected P0-C corrupted rgb444 error, got: {:?}",
        p0c_corrupt.errors
    );

    // P0-D: invalid mono-lut palette (nibble > 7).
    let p0d_mono = run_verify(
        serde_json::json!([
            {
                "id": "pal.bad_mono",
                "offset": 0x2f0,
                "size": 2,
                "status": "mapped",
                "format_id": "ws.palette.mono-lut",
                "mapping": { "kind": "raw-image" }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0d_mono
            .errors
            .iter()
            .any(|e| e.id == "pal.bad_mono" && e.message.contains("invalid mono-lut")),
        "expected P0-D invalid mono-lut error, got: {:?}",
        p0d_mono.errors
    );

    // P0-E: 4bpp tileset referencing mono-lut or rgb444-4color palette.
    let p0e_bpp = run_verify(
        serde_json::json!([
            {
                "id": "pal.mono",
                "offset": 0x2e0,
                "size": 2,
                "status": "mapped",
                "format_id": "ws.palette.mono-lut",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "pal.4c",
                "offset": 0x2c0,
                "size": 16,
                "status": "mapped",
                "format_id": "ws.palette.rgb444-4color",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "tiles.4bpp_mono",
                "offset": 0x300,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.mono" }
                }
            },
            {
                "id": "tiles.4bpp_4c",
                "offset": 0x340,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-packed",
                "mapping": {
                    "kind": "raw-image",
                    "relations": { "palette": "pal.4c" }
                }
            }
        ]),
        serde_json::json!([]),
    );
    assert!(
        p0e_bpp
            .errors
            .iter()
            .any(|e| e.id == "tiles.4bpp_mono"
                && e.message.contains("4bpp tileset cannot reference")),
        "expected P0-E 4bpp+mono-lut error, got: {:?}",
        p0e_bpp.errors
    );
    assert!(
        p0e_bpp
            .errors
            .iter()
            .any(|e| e.id == "tiles.4bpp_4c" && e.message.contains("4bpp tileset cannot reference")),
        "expected P0-E 4bpp+rgb444-4color error, got: {:?}",
        p0e_bpp.errors
    );

    // P0-F: non-uniform free_space without explicit fill.
    let p0f_dirty = run_verify(
        serde_json::json!([]),
        serde_json::json!([{ "offset": 0x1200, "size": 0x100 }]),
    );
    assert!(
        p0f_dirty
            .errors
            .iter()
            .any(|e| e.id == "free_space" && e.message.contains("not uniform fill")),
        "expected P0-F non-uniform free_space error, got: {:?}",
        p0f_dirty.errors
    );
}

#[test]
fn formatkit_v1_dict_codecs_decode_from_rom_dict_offset_and_length() {
    let mut rom = vec![0u8; 0x2000];
    let dict_off = 0x1000usize;
    let dict_len = 0x200usize;
    for (i, b) in rom[dict_off..dict_off + dict_len].iter_mut().enumerate() {
        *b = ((i * 13 + 7) & 0xff) as u8;
    }

    let row_raw = [
        &rom[dict_off..dict_off + 4],
        &rom[dict_off..dict_off + 4],
        &rom[dict_off + 4..dict_off + 8],
        &rom[dict_off + 8..dict_off + 12],
    ]
    .concat();
    let row_enc =
        ws_compress::rowdict_rle::encode_with_dict(&row_raw, &rom[dict_off..dict_off + dict_len])
            .unwrap();
    rom[0x100..0x100 + row_enc.len()].copy_from_slice(&row_enc);

    let tile_raw = [
        &rom[dict_off..dict_off + 32],
        &rom[dict_off..dict_off + 32],
        &rom[dict_off + 32..dict_off + 64],
    ]
    .concat();
    let tile_enc =
        ws_compress::tiledict_rle::encode_with_dict(&tile_raw, &rom[dict_off..dict_off + dict_len])
            .unwrap();
    rom[0x200..0x200 + tile_enc.len()].copy_from_slice(&tile_enc);

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "rowdict_rom",
                "offset": 0x100,
                "size": row_enc.len(),
                "sha256": sha256_hex(&row_enc),
                "status": "mapped",
                "format_id": "ws.codec.rowdict-rle",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_params": {
                            "dict_offset": dict_off,
                            "dict_length": dict_len,
                            "decoded_length": row_raw.len()
                        }
                    },
                    "inner_format": "other"
                },
                "verified": true
            },
            {
                "id": "tiledict_rom",
                "offset": 0x200,
                "size": tile_enc.len(),
                "sha256": sha256_hex(&tile_enc),
                "status": "mapped",
                "format_id": "ws.codec.tiledict-rle",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_params": {
                            "dict_offset": dict_off,
                            "dict_length": dict_len,
                            "decoded_length": tile_raw.len()
                        }
                    },
                    "inner_format": "other"
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let report = loaded.verify(&Charmaps::default(), &rom).unwrap();
    assert!(report.ok(), "{:?}", report.errors);
    let dec_row = ws_assets::decode_asset(&map, &Charmaps::default(), &rom, "rowdict_rom").unwrap();
    assert_eq!(dec_row.decoded, row_raw);
    let dec_tile =
        ws_assets::decode_asset(&map, &Charmaps::default(), &rom, "tiledict_rom").unwrap();
    assert_eq!(dec_tile.decoded, tile_raw);
}

#[test]
fn formatkit_v1_header_bytes_across_tiles_tilemap_palettes_verify_and_replace() {
    let mut rom = vec![0u8; ws_rom::MIN_ROM_SIZE];

    // 1) ws.palette.rgb444 with header_bytes = 2 (header has 0xF000 high-nibble bits!) + 2 sub-palettes (64 B)
    let pal2_off = 0x100usize;
    let mut pal2_raw = vec![0xFFu8, 0xFF];
    for sub in 0..2u16 {
        for c in 0..16u16 {
            let word = ((sub * 4 + (c & 3)) << 8) | ((c & 7) << 4) | (c & 0xF);
            pal2_raw.extend_from_slice(&(word & 0x0FFF).to_le_bytes());
        }
    }
    rom[pal2_off..pal2_off + pal2_raw.len()].copy_from_slice(&pal2_raw);

    // 2) ws.palette.rgb444 with header_bytes = 6 (header has 0xF000 high-nibble bits!) + 1 sub-palette (32 B)
    let pal6_off = 0x200usize;
    let mut pal6_raw = vec![0xFEu8, 0xFF, 0xAB, 0xCD, 0xEF, 0xF0];
    for c in 0..16u16 {
        let word = (c << 8) | (c << 4) | c;
        pal6_raw.extend_from_slice(&(word & 0x0FFF).to_le_bytes());
    }
    rom[pal6_off..pal6_off + pal6_raw.len()].copy_from_slice(&pal6_raw);

    // 3) ws.palette.mono-lut with header_bytes = 2 (header has nibbles > 7!) + 2 sub-palettes (4 B)
    let mono_off = 0x300usize;
    let mono_raw = vec![0xFFu8, 0x88, 0x76, 0x54, 0x32, 0x10];
    rom[mono_off..mono_off + mono_raw.len()].copy_from_slice(&mono_raw);

    // 4) ws.tiles.2bpp-planar with header_bytes = 4 + 2 tiles (32 B)
    let t2_off = 0x400usize;
    let mut t2_raw = vec![0x11u8, 0x22, 0x33, 0x44];
    t2_raw.extend((0..32u8).map(|i| i.wrapping_mul(3)));
    rom[t2_off..t2_off + t2_raw.len()].copy_from_slice(&t2_raw);

    // 5) ws.tiles.4bpp-planar with header_bytes = 2 + 2 tiles (64 B)
    let t4_off = 0x500usize;
    let mut t4_raw = vec![0xDEu8, 0xAD];
    t4_raw.extend((0..64u8).map(|i| i.wrapping_mul(7)));
    rom[t4_off..t4_off + t4_raw.len()].copy_from_slice(&t4_raw);

    // 6) ws.tiles.4bpp-planar referencing pal_rgb444_hdr6 with palette_index = 0
    let t4_ref6_off = 0x600usize;
    let t4_ref6_raw: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(11)).collect();
    rom[t4_ref6_off..t4_ref6_off + t4_ref6_raw.len()].copy_from_slice(&t4_ref6_raw);

    // 7) ws.tilemap.ws-word with header_bytes = 4 + 2x2 map (8 B)
    let tm_off = 0x700usize;
    let mut tm_raw = vec![0xAAu8, 0xBB, 0xCC, 0xDD];
    for cell in [0u16, 1, 1, 0] {
        tm_raw.extend_from_slice(&cell.to_le_bytes());
    }
    rom[tm_off..tm_off + tm_raw.len()].copy_from_slice(&tm_raw);

    ws_assets::fix_checksum(&mut rom).unwrap();

    let make_doc = |ref6_pal_idx: u64| {
        serde_json::json!({
            "schema": FORMATKIT_SCHEMA,
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "pal_rgb444_hdr2",
                    "offset": pal2_off,
                    "size": pal2_raw.len(),
                    "sha256": sha256_hex(&pal2_raw),
                    "status": "mapped",
                    "format_id": "ws.palette.rgb444",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 2 } }
                    },
                    "verified": true
                },
                {
                    "id": "pal_rgb444_hdr6",
                    "offset": pal6_off,
                    "size": pal6_raw.len(),
                    "sha256": sha256_hex(&pal6_raw),
                    "status": "mapped",
                    "format_id": "ws.palette.rgb444",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 6 } }
                    },
                    "verified": true
                },
                {
                    "id": "pal_mono_hdr2",
                    "offset": mono_off,
                    "size": mono_raw.len(),
                    "sha256": sha256_hex(&mono_raw),
                    "status": "mapped",
                    "format_id": "ws.palette.mono-lut",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 2 } }
                    },
                    "verified": true
                },
                {
                    "id": "tiles_2bpp_hdr4",
                    "offset": t2_off,
                    "size": t2_raw.len(),
                    "sha256": sha256_hex(&t2_raw),
                    "status": "mapped",
                    "format_id": "ws.tiles.2bpp-planar",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 4, "width": 2, "palette_index": 1 } },
                        "relations": { "palette": "pal_mono_hdr2" }
                    },
                    "verified": true
                },
                {
                    "id": "tiles_4bpp_hdr2",
                    "offset": t4_off,
                    "size": t4_raw.len(),
                    "sha256": sha256_hex(&t4_raw),
                    "status": "mapped",
                    "format_id": "ws.tiles.4bpp-planar",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 2, "width": 2, "palette_index": 1 } },
                        "relations": { "palette": "pal_rgb444_hdr2" }
                    },
                    "verified": true
                },
                {
                    "id": "tiles_4bpp_ref6",
                    "offset": t4_ref6_off,
                    "size": t4_ref6_raw.len(),
                    "sha256": sha256_hex(&t4_ref6_raw),
                    "status": "mapped",
                    "format_id": "ws.tiles.4bpp-planar",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "width": 1, "palette_index": ref6_pal_idx } },
                        "relations": { "palette": "pal_rgb444_hdr6" }
                    },
                    "verified": true
                },
                {
                    "id": "tilemap_hdr4",
                    "offset": tm_off,
                    "size": tm_raw.len(),
                    "sha256": sha256_hex(&tm_raw),
                    "status": "mapped",
                    "format_id": "ws.tilemap.ws-word",
                    "mapping": {
                        "kind": "raw-image",
                        "params": { "format": { "header_bytes": 4, "width": 2, "height": 2 } },
                        "relations": { "tiles": "tiles_4bpp_hdr2", "palette": "pal_rgb444_hdr2" }
                    },
                    "verified": true
                }
            ]
        })
    };

    // Valid map: P0-B (n_sub), P0-C (hi_nibble), P0-D (mono-lut <= 7), and rendering all pass!
    let fk_bytes = serde_json::to_vec(&make_doc(0)).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let cm = Charmaps::default();
    let report = loaded.verify(&cm, &rom).unwrap();
    assert!(report.ok(), "verify errors: {:?}", report.errors);

    // Out-of-bounds palette_index (1 >= n_sub=1) on pal_rgb444_hdr6 is caught by P0-B!
    let bad_bytes = serde_json::to_vec(&make_doc(1)).unwrap();
    let bad_loaded = LoadedAssetMap::from_json(&bad_bytes).unwrap();
    let bad_report = bad_loaded.verify(&cm, &rom).unwrap();
    assert!(!bad_report.ok());
    assert!(bad_report.errors.iter().any(|e| {
        e.id == "tiles_4bpp_ref6"
            && e.message.contains("palette_index 1 out of bounds")
            && e.message.contains("1 sub-palette(s)")
    }));

    // Replace round-trip on tiles_4bpp_hdr2 preserves header_bytes [0xDE, 0xAD] verbatim.
    let map = loaded.to_asset_map().unwrap();
    let new_tiles = vec![0x55u8; 64];
    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles_4bpp_hdr2".into(),
            input: ws_assets::ReplaceInput::Bytes(new_tiles.clone()),
        },
    )
    .unwrap();
    assert_eq!(&outcome.rom[t4_off..t4_off + 2], &[0xDE, 0xAD]);
    assert_eq!(&outcome.rom[t4_off + 2..t4_off + 66], &new_tiles[..]);
    let post_report = ws_assets::verify(&outcome.map, &cm, &outcome.rom).unwrap();
    assert!(
        post_report.ok(),
        "post-replace errors: {:?}",
        post_report.errors
    );

    // Replace round-trip on pal_rgb444_hdr2 preserves header_bytes [0xFF, 0xFF] verbatim.
    let mut new_pal = vec![0u8; 64];
    for (i, chunk) in new_pal.chunks_exact_mut(2).enumerate() {
        let word = ((i as u16) & 0x0FFF).to_le_bytes();
        chunk.copy_from_slice(&word);
    }
    let pal_outcome = ws_assets::replace(
        &outcome.map,
        &cm,
        &outcome.rom,
        &ws_assets::Replacement {
            id: "pal_rgb444_hdr2".into(),
            input: ws_assets::ReplaceInput::Bytes(new_pal.clone()),
        },
    )
    .unwrap();
    assert_eq!(&pal_outcome.rom[pal2_off..pal2_off + 2], &[0xFF, 0xFF]);
    assert_eq!(&pal_outcome.rom[pal2_off + 2..pal2_off + 66], &new_pal[..]);
    let post_pal_report = ws_assets::verify(&pal_outcome.map, &cm, &pal_outcome.rom).unwrap();
    assert!(
        post_pal_report.ok(),
        "post-palette-replace errors: {:?}",
        post_pal_report.errors
    );
}

#[test]
fn formatkit_v1_typed_headers_u16_tile_count_word_count_byte_length_and_u8_wh() {
    let mut rom = vec![0u8; ws_rom::MIN_ROM_SIZE];

    // 1) Tiles with u16-tile-count (2 tiles = 32 B) + header_bytes: 2 + trailer_bytes: 2, compressed
    let mut framed_tiles = vec![0x99u8, 0x88]; // header_bytes
    framed_tiles.extend_from_slice(&2u16.to_le_bytes()); // u16-tile-count = 2
    framed_tiles.extend((0..32u8).map(|i| i.wrapping_mul(5))); // 2 x 2bpp tiles
    framed_tiles.extend_from_slice(&[0x34, 0x12]); // trailer_bytes
    let tiles_enc = ws_compress::lz_rle_7f::encode(&framed_tiles).unwrap();
    let tiles_off = 0x100usize;
    rom[tiles_off..tiles_off + tiles_enc.len()].copy_from_slice(&tiles_enc);

    // 2) Palette with u16-word-count (16 words = 32 B)
    let pal_off = 0x300usize;
    let mut pal_raw = Vec::new();
    pal_raw.extend_from_slice(&16u16.to_le_bytes());
    for c in 0..16u16 {
        pal_raw.extend_from_slice(&((c << 4) | c).to_le_bytes());
    }
    rom[pal_off..pal_off + pal_raw.len()].copy_from_slice(&pal_raw);

    // 3) Tiles with u16-byte-length (16 B = 1 2bpp tile)
    let bl_off = 0x400usize;
    let mut bl_raw = Vec::new();
    bl_raw.extend_from_slice(&16u16.to_le_bytes());
    bl_raw.extend_from_slice(&[0x33u8; 16]);
    rom[bl_off..bl_off + bl_raw.len()].copy_from_slice(&bl_raw);

    // 4) Tilemap with u8-width-height (2x2 word cells = 8 B)
    let tm_off = 0x500usize;
    let mut tm_raw = vec![2u8, 2];
    for cell in [0u16, 1, 0, 1] {
        tm_raw.extend_from_slice(&cell.to_le_bytes());
    }
    rom[tm_off..tm_off + tm_raw.len()].copy_from_slice(&tm_raw);

    // Reserve free space for growing tiles_counted
    let free_off = 0x800usize;
    let free_len = 0x400usize;
    rom[free_off..free_off + free_len].fill(0xFF);
    ws_assets::fix_checksum(&mut rom).unwrap();

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "free_space": [{ "offset": free_off, "size": free_len }],
        "entries": [
            {
                "id": "tiles_counted",
                "offset": tiles_off,
                "size": tiles_enc.len(),
                "reserved_capacity": 0x100,
                "sha256": sha256_hex(&tiles_enc),
                "status": "mapped",
                "format_id": "ws.codec.lz-rle-7f",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "format": {
                            "bpp": 2,
                            "layout": "planar",
                            "width": 2,
                            "header": "u16-tile-count",
                            "header_bytes": 2,
                            "trailer_bytes": 2
                        }
                    },
                    "inner_format": "tiles"
                },
                "verified": true
            },
            {
                "id": "pal_words",
                "offset": pal_off,
                "size": pal_raw.len(),
                "sha256": sha256_hex(&pal_raw),
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "header": "u16-word-count" } }
                },
                "verified": true
            },
            {
                "id": "tiles_bytelen",
                "offset": bl_off,
                "size": bl_raw.len(),
                "sha256": sha256_hex(&bl_raw),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "header": "u16-byte-length", "width": 1 } }
                },
                "verified": true
            },
            {
                "id": "tm_u8wh",
                "offset": tm_off,
                "size": tm_raw.len(),
                "sha256": sha256_hex(&tm_raw),
                "status": "mapped",
                "format_id": "ws.tilemap.ws-word",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "header": "u8-width-height", "width": 2, "height": 2 } },
                    "relations": { "tiles": "tiles_counted", "palette": "pal_words" }
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let cm = Charmaps::default();
    let report = loaded.verify(&cm, &rom).unwrap();
    assert!(report.ok(), "verify errors: {:?}", report.errors);

    // Replace tiles_counted with 3 tiles (48 B): header_bytes [0x99, 0x88], u16-tile-count -> 3, trailer [0x34, 0x12]!
    let map = loaded.to_asset_map().unwrap();
    let three_tiles: Vec<u8> = (0..48u8).map(|i| i.wrapping_mul(3)).collect();
    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles_counted".into(),
            input: ws_assets::ReplaceInput::Bytes(three_tiles.clone()),
        },
    )
    .unwrap();
    let post_report = ws_assets::verify(&outcome.map, &cm, &outcome.rom).unwrap();
    assert!(
        post_report.ok(),
        "post-replace errors: {:?}",
        post_report.errors
    );

    let updated = outcome.map.asset("tiles_counted").unwrap();
    let raw_dec = ws_compress::lz_rle_7f::decode(
        &outcome.rom[updated.offset.0 as usize
            ..updated.offset.0 as usize + updated.length.unwrap().0 as usize],
        1024,
    )
    .unwrap();
    assert_eq!(&raw_dec.bytes[..2], &[0x99, 0x88]);
    assert_eq!(&raw_dec.bytes[2..4], &3u16.to_le_bytes());
    assert_eq!(&raw_dec.bytes[4..52], &three_tiles[..]);
    assert_eq!(&raw_dec.bytes[52..54], &[0x34, 0x12]);
}

#[test]
fn formatkit_v1_codec_header_and_trailer_bytes_mapping_and_replace() {
    let mut rom = vec![0u8; 65536];

    // 1) ws.codec.lz-word16-msb entry with top-level codec_header_bytes (4) & codec_trailer_bytes (2)
    let raw_blob: Vec<u8> = (0..48u8).map(|i| i.wrapping_mul(11)).collect();
    let blob_comp = ws_compress::lz_word16_msb::encode(&raw_blob).unwrap();
    let blob_hdr = [0x41u8, 0x42, 0x43, 0x44];
    let blob_trl = [0x55u8, 0xAA];
    let mut blob_stored = Vec::new();
    blob_stored.extend_from_slice(&blob_hdr);
    blob_stored.extend_from_slice(&blob_comp);
    blob_stored.extend_from_slice(&blob_trl);
    let blob_off = 0x100usize;
    rom[blob_off..blob_off + blob_stored.len()].copy_from_slice(&blob_stored);

    // 2) ws.tiles.2bpp-planar entry combining BOTH outer codec_header_bytes/codec_trailer_bytes
    //    AND inner format.header_bytes/format.trailer_bytes!
    let orig_tiles: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(5)).collect();
    let mut inner = vec![0x99u8, 0x88]; // format.header_bytes
    inner.extend_from_slice(&orig_tiles);
    inner.extend_from_slice(&[0x34, 0x12]); // format.trailer_bytes
    let tiles_comp = ws_compress::lz_rle_7f::encode(&inner).unwrap();
    let outer_hdr = [0xDEu8, 0xAD, 0xBE, 0xEF]; // codec_header_bytes
    let outer_trl = [0xCAu8, 0xFE]; // codec_trailer_bytes
    let mut tiles_stored = Vec::new();
    tiles_stored.extend_from_slice(&outer_hdr);
    tiles_stored.extend_from_slice(&tiles_comp);
    tiles_stored.extend_from_slice(&outer_trl);
    let tiles_off = 0x300usize;
    rom[tiles_off..tiles_off + tiles_stored.len()].copy_from_slice(&tiles_stored);

    ws_assets::fix_checksum(&mut rom).unwrap();

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "codec_blob",
                "offset": blob_off,
                "size": blob_stored.len(),
                "sha256": sha256_hex(&blob_stored),
                "status": "mapped",
                "format_id": "ws.codec.lz-word16-msb",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec_header_bytes": 4,
                        "codec_trailer_bytes": 2
                    }
                },
                "verified": true
            },
            {
                "id": "tiles_dual_framed",
                "offset": tiles_off,
                "size": tiles_stored.len(),
                "sha256": sha256_hex(&tiles_stored),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "compressed",
                    "params": {
                        "codec": "ws-lz-rle-7f",
                        "codec_header_bytes": 4,
                        "codec_trailer_bytes": 2,
                        "format": {
                            "width": 2,
                            "header_bytes": 2,
                            "trailer_bytes": 2
                        }
                    }
                },
                "verified": true
            }
        ]
    });

    let fk_bytes = serde_json::to_vec(&doc).unwrap();
    let loaded = LoadedAssetMap::from_json(&fk_bytes).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::default();

    // Verify both entries cleanly.
    let report = ws_assets::verify(&map, &cm, &rom).unwrap();
    assert!(report.ok(), "verify errors: {:?}", report.errors);

    // Check decoded payloads.
    let dec_blob = ws_assets::decode_asset(&map, &cm, &rom, "codec_blob").unwrap();
    assert_eq!(dec_blob.decoded, raw_blob);
    assert_eq!(dec_blob.length, blob_stored.len());

    let dec_tiles = ws_assets::decode_asset(&map, &cm, &rom, "tiles_dual_framed").unwrap();
    assert_eq!(dec_tiles.decoded, orig_tiles);
    assert_eq!(dec_tiles.length, tiles_stored.len());

    // Replace tiles_dual_framed and verify BOTH outer container framing and inner format framing
    // are preserved verbatim!
    let new_tiles = vec![0x77u8; 32];
    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles_dual_framed".into(),
            input: ws_assets::ReplaceInput::Bytes(new_tiles.clone()),
        },
    )
    .unwrap();
    let post_report = ws_assets::verify(&outcome.map, &cm, &outcome.rom).unwrap();
    assert!(
        post_report.ok(),
        "post-replace errors: {:?}",
        post_report.errors
    );

    let updated = outcome.map.asset("tiles_dual_framed").unwrap();
    let off = updated.offset.0 as usize;
    let len = updated.length.unwrap().0 as usize;
    let slice = &outcome.rom[off..off + len];
    assert_eq!(
        &slice[..4],
        &outer_hdr,
        "outer codec_header_bytes preserved"
    );
    assert_eq!(
        &slice[len - 2..],
        &outer_trl,
        "outer codec_trailer_bytes preserved"
    );
    let inner_dec = ws_compress::lz_rle_7f::decode(&slice[4..len - 2], 1024).unwrap();
    assert_eq!(
        &inner_dec.bytes[..2],
        &[0x99, 0x88],
        "inner format.header_bytes preserved"
    );
    assert_eq!(&inner_dec.bytes[2..34], &new_tiles[..]);
    assert_eq!(
        &inner_dec.bytes[34..36],
        &[0x34, 0x12],
        "inner format.trailer_bytes preserved"
    );
}

#[test]
fn all_zero_palette_falls_back_to_grayscale_on_extract_and_replace() {
    let mut rom = vec![0u8; 65536];

    // 2bpp tile with pixels cycling through indices 0, 1, 2, 3.
    let mut px2 = [0u8; 64];
    for (i, p) in px2.iter_mut().enumerate() {
        *p = (i % 4) as u8;
    }
    let tile2 = ws_gfx::encode_tile(&px2, ws_gfx::TileFormat::Bpp2);
    let tiles2_off = 0x100usize;
    rom[tiles2_off..tiles2_off + tile2.len()].copy_from_slice(&tile2);

    // 4bpp tile with pixels cycling through indices 0..16.
    let mut px4 = [0u8; 64];
    for (i, p) in px4.iter_mut().enumerate() {
        *p = (i % 16) as u8;
    }
    let tile4 = ws_gfx::encode_tile(&px4, ws_gfx::TileFormat::Bpp4Planar);
    let tiles4_off = 0x140usize;
    rom[tiles4_off..tiles4_off + tile4.len()].copy_from_slice(&tile4);

    // 1x1 tilemap referencing tile 0, palette 0.
    let tm_off = 0x180usize;
    rom[tm_off..tm_off + 2].copy_from_slice(&0u16.to_le_bytes());

    // All-zero rgb444 palette (32 bytes of 0x00 -> all black).
    let pal_zero_off = 0x200usize;
    let pal_zero = vec![0u8; 32];
    rom[pal_zero_off..pal_zero_off + 32].copy_from_slice(&pal_zero);

    // All-black mono-lut palette (2 bytes of 0x77 -> shade 7 for all 4 entries -> all black).
    let pal_mono_off = 0x240usize;
    let pal_mono = [0x77u8, 0x77u8];
    rom[pal_mono_off..pal_mono_off + 2].copy_from_slice(&pal_mono);

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "pal_zero",
                "offset": pal_zero_off,
                "size": 32,
                "sha256": sha256_hex(&pal_zero),
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "pal_mono_black",
                "offset": pal_mono_off,
                "size": 2,
                "sha256": sha256_hex(&pal_mono),
                "status": "mapped",
                "format_id": "ws.palette.mono-lut",
                "mapping": { "kind": "raw-image" }
            },
            {
                "id": "tiles_2bpp_rgb",
                "offset": tiles2_off,
                "size": tile2.len(),
                "sha256": sha256_hex(&tile2),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1 } },
                    "relations": { "palette": "pal_zero" }
                }
            },
            {
                "id": "tiles_2bpp_mono",
                "offset": tiles2_off,
                "size": tile2.len(),
                "sha256": sha256_hex(&tile2),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1 } },
                    "relations": { "palette": "pal_mono_black" }
                }
            },
            {
                "id": "tiles_4bpp_rgb",
                "offset": tiles4_off,
                "size": tile4.len(),
                "sha256": sha256_hex(&tile4),
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1 } },
                    "relations": { "palette": "pal_zero" }
                }
            },
            {
                "id": "tm_zero",
                "offset": tm_off,
                "size": 2,
                "sha256": sha256_hex(&rom[tm_off..tm_off + 2]),
                "status": "mapped",
                "format_id": "ws.tilemap.ws-word",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1, "height": 1 } },
                    "relations": { "tiles": "tiles_2bpp_rgb", "palette": "pal_zero" }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::default();

    let ext = ws_assets::extract(&map, &cm, &rom).unwrap();
    assert_eq!(ext.failures, 0);

    let ramp4 = ws_assets::grayscale_rgba(4);
    let ramp16 = ws_assets::grayscale_rgba(16);

    let img_for = |name: &str| {
        ext.files
            .iter()
            .find_map(|(n, f)| match (n.as_str(), f) {
                (k, ws_assets::ExtractedFile::Image(img)) if k == name => Some(img.clone()),
                _ => None,
            })
            .unwrap()
    };

    // 2bpp rgb444 all-zero palette falls back to 4-shade grayscale ramp.
    let img2 = img_for("tiles_2bpp_rgb.png");
    for (i, expected) in ramp4.iter().enumerate().take(4) {
        assert_eq!(&img2.rgba[i * 4..(i + 1) * 4], expected);
    }
    // 2bpp mono-lut all-black palette falls back to 4-shade grayscale ramp.
    let img2_mono = img_for("tiles_2bpp_mono.png");
    assert_eq!(img2_mono.rgba, img2.rgba);

    // 4bpp rgb444 all-zero palette falls back to 16-shade grayscale ramp.
    let img4 = img_for("tiles_4bpp_rgb.png");
    for (i, expected) in ramp16.iter().enumerate() {
        assert_eq!(&img4.rgba[i * 4..(i + 1) * 4], expected);
    }

    // Tilemap with all-zero palette falls back to 4-shade grayscale ramp.
    let img_tm = img_for("tm_zero.png");
    assert_eq!(img_tm.rgba, img2.rgba);

    // Replace 2bpp tiles with an edited grayscale PNG -> zero approximated pixels.
    let mut edited2 = img2.clone();
    edited2.rgba[0..4].copy_from_slice(&ramp4[3]);
    edited2.rgba[4..8].copy_from_slice(&ramp4[2]);
    let out2 = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles_2bpp_rgb".into(),
            input: ws_assets::ReplaceInput::Image(edited2.clone()),
        },
    )
    .unwrap();
    assert_eq!(out2.approximated_pixels, 0);
    let re_ext2 = ws_assets::render_tiles(&out2.map, &cm, &out2.rom, "tiles_2bpp_rgb").unwrap();
    assert_eq!(re_ext2.rgba, edited2.rgba);

    // Replace 4bpp tiles with an edited grayscale PNG -> zero approximated pixels.
    let mut edited4 = img4.clone();
    edited4.rgba[0..4].copy_from_slice(&ramp16[15]);
    edited4.rgba[4..8].copy_from_slice(&ramp16[7]);
    let out4 = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles_4bpp_rgb".into(),
            input: ws_assets::ReplaceInput::Image(edited4.clone()),
        },
    )
    .unwrap();
    assert_eq!(out4.approximated_pixels, 0);
    let re_ext4 = ws_assets::render_tiles(&out4.map, &cm, &out4.rom, "tiles_4bpp_rgb").unwrap();
    assert_eq!(re_ext4.rgba, edited4.rgba);

    // Replace tilemap with an edited grayscale PNG -> zero approximated pixels.
    let mut edited_tm = img_tm.clone();
    edited_tm.rgba[0..4].copy_from_slice(&ramp4[2]);
    let out_tm = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tm_zero".into(),
            input: ws_assets::ReplaceInput::Image(edited_tm.clone()),
        },
    )
    .unwrap();
    assert_eq!(out_tm.approximated_pixels, 0);
    let re_tm = ws_assets::render_tilemap(&out_tm.map, &cm, &out_tm.rom, "tm_zero").unwrap();
    assert_eq!(re_tm.rgba, edited_tm.rgba);
}

#[test]
fn missing_subset_palette_falls_back_gracefully_on_extract_and_replace() {
    let mut rom = vec![0u8; 65536];
    let mut px2 = [0u8; 64];
    for (i, p) in px2.iter_mut().enumerate() {
        *p = (i % 4) as u8;
    }
    let tile2 = ws_gfx::encode_tile(&px2, ws_gfx::TileFormat::Bpp2);
    let tiles_off = 0x100usize;
    rom[tiles_off..tiles_off + tile2.len()].copy_from_slice(&tile2);

    let tm_off = 0x140usize;
    rom[tm_off..tm_off + 2].copy_from_slice(&0u16.to_le_bytes());

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "subset_tiles",
                "offset": tiles_off,
                "size": tile2.len(),
                "sha256": sha256_hex(&tile2),
                "status": "mapped",
                "format_id": "ws.tiles.2bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1 } },
                    "relations": { "palette": "palette_omitted_from_subset" }
                }
            },
            {
                "id": "subset_tm",
                "offset": tm_off,
                "size": 2,
                "sha256": sha256_hex(&rom[tm_off..tm_off + 2]),
                "status": "mapped",
                "format_id": "ws.tilemap.ws-word",
                "mapping": {
                    "kind": "raw-image",
                    "params": { "format": { "width": 1, "height": 1 } },
                    "relations": {
                        "tiles": "subset_tiles",
                        "palette": "palette_omitted_from_subset"
                    }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::default();

    let ext = ws_assets::extract(&map, &cm, &rom).unwrap();
    assert_eq!(ext.failures, 0, "subset extract failed: {}", ext.index);

    let ramp4 = ws_assets::grayscale_rgba(4);
    let tiles_img = ext
        .files
        .iter()
        .find_map(|(n, f)| match (n.as_str(), f) {
            ("subset_tiles.png", ws_assets::ExtractedFile::Image(img)) => Some(img.clone()),
            _ => None,
        })
        .unwrap();
    for (i, expected) in ramp4.iter().enumerate().take(4) {
        assert_eq!(&tiles_img.rgba[i * 4..(i + 1) * 4], expected);
    }

    let mut edited = tiles_img.clone();
    edited.rgba[0..4].copy_from_slice(&ramp4[3]);
    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "subset_tiles".into(),
            input: ws_assets::ReplaceInput::Image(edited.clone()),
        },
    )
    .unwrap();
    assert_eq!(outcome.approximated_pixels, 0);
}

#[test]
fn formatkit_v1_inner_format_data_table_takes_precedence_and_plain_ws_text_extracts_as_txt() {
    let mut rom = vec![0u8; 65536];
    // Shift-JIS for "テスト" (0x83 0x65 0x83 0x58 0x83 0x67) + NUL terminator.
    let sjis_bytes = [0x83u8, 0x65, 0x83, 0x58, 0x83, 0x67, 0x00];
    let text_off = 0x100usize;
    rom[text_off..text_off + sjis_bytes.len()].copy_from_slice(&sjis_bytes);
    // Binary header mixed with Shift-JIS: invalid as pure CP932, must remain DataTable.
    let mixed_bytes = [0xffu8, 0xfe, 0x83, 0x65, 0x00];
    let mixed_off = 0x200usize;
    rom[mixed_off..mixed_off + mixed_bytes.len()].copy_from_slice(&mixed_bytes);

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "sjis_dialogue",
                "offset": text_off,
                "size": sjis_bytes.len(),
                "sha256": sha256_hex(&sjis_bytes),
                "status": "mapped",
                "format_id": "ws.text.shift-jis",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "script",
                    "relations": { "charmap": "shift-jis" },
                    "params": {
                        "charmap_source": {
                            "inline": {
                                "schema": "swankit-charmap/1",
                                "encoding": "shift-jis",
                                "controls": [{ "code": 0, "ends": true }]
                            }
                        }
                    }
                },
                "verified": true
            },
            {
                "id": "mixed_script_table",
                "offset": mixed_off,
                "size": mixed_bytes.len(),
                "sha256": sha256_hex(&mixed_bytes),
                "status": "mapped",
                "format_id": "ws.text.shift-jis",
                "mapping": {
                    "kind": "opaque",
                    "inner_format": "data-table",
                    "opaque_class": "script"
                },
                "verified": true
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    assert_eq!(
        map.asset("sjis_dialogue").unwrap().kind,
        ws_assets::Kind::Text
    );
    assert_eq!(
        map.asset("mixed_script_table").unwrap().kind,
        ws_assets::Kind::DataTable
    );

    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();
    let report = loaded.verify(&cm, &rom).unwrap();
    assert!(
        report.ok(),
        "expected verify pass, got errors: {:?}",
        report.errors
    );
    let ext = ws_assets::extract(&map, &cm, &rom).unwrap();
    assert_eq!(ext.failures, 0, "extract errors: {}", ext.index);

    let names: Vec<&str> = ext.files.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"sjis_dialogue.txt"));
    assert!(names.contains(&"sjis_dialogue.codes.tsv"));
    assert!(names.contains(&"mixed_script_table.bin"));

    let txt = ext
        .files
        .iter()
        .find_map(|(n, f)| match (n.as_str(), f) {
            ("sjis_dialogue.txt", ws_assets::ExtractedFile::Bytes(b)) => {
                Some(String::from_utf8(b.clone()).unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(txt, "テスト\n");

    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "sjis_dialogue".into(),
            input: ws_assets::ReplaceInput::Text("OK".into()),
        },
    )
    .unwrap();
    assert_eq!(&outcome.rom[text_off..text_off + 3], b"OK\0");
}

#[test]
fn inline_palettes_preview_honored_per_asset_on_4bpp_planar_extract_and_replace() {
    let mut rom = vec![0u8; 65536];
    // Tile 0: every pixel uses color index 1 (plane 0 = 0xff, planes 1..3 = 0x00).
    let mut tile_a = [0u8; 32];
    for row in 0..8 {
        tile_a[row * 4] = 0xff;
    }
    // Tile 1: every pixel uses color index 2 (plane 1 = 0xff).
    let mut tile_b = [0u8; 32];
    for row in 0..8 {
        tile_b[row * 4 + 1] = 0xff;
    }
    let off_a = 0x100usize;
    let off_b = 0x200usize;
    rom[off_a..off_a + 32].copy_from_slice(&tile_a);
    rom[off_b..off_b + 32].copy_from_slice(&tile_b);

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "tiles.preview.a",
                "offset": off_a,
                "size": 32,
                "sha256": sha256_hex(&tile_a),
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tiles",
                    "params": {
                        "format": { "bpp": 4, "layout": "planar", "width": 1 },
                        "inline_palettes": {
                            "preview": {
                                "colors": ["#004400", "#ff0000", "#00ff00", "#0000ff"]
                            }
                        }
                    }
                },
                "verified": true
            },
            {
                "id": "tiles.preview.b",
                "offset": off_b,
                "size": 32,
                "sha256": sha256_hex(&tile_b),
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tiles",
                    "params": {
                        "format": { "bpp": 4, "layout": "planar", "width": 1 },
                        "inline_palettes": {
                            "preview": {
                                "colors": ["#000000", "#112233", "#ffcc00", "#ffffff"]
                            }
                        }
                    }
                },
                "verified": true
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();
    let report = loaded.verify(&cm, &rom).unwrap();
    assert!(report.ok(), "verify errors: {:?}", report.errors);

    let img_a = ws_assets::render_tiles(&map, &cm, &rom, "tiles.preview.a").unwrap();
    let img_b = ws_assets::render_tiles(&map, &cm, &rom, "tiles.preview.b").unwrap();
    // Entry A pixel (0,0) is color index 1 -> #ff0000 (not grayscale!).
    assert_eq!(&img_a.rgba[0..4], &[0xff, 0x00, 0x00, 0xff]);
    // Entry B pixel (0,0) is color index 2 -> #ffcc00 (distinct from Entry A's preview!).
    assert_eq!(&img_b.rgba[0..4], &[0xff, 0xcc, 0x00, 0xff]);

    // Edit Entry A: set pixel (0,0) to color index 3 (#0000ff) and replace.
    let mut edited = img_a.clone();
    edited.rgba[0..4].copy_from_slice(&[0x00, 0x00, 0xff, 0xff]);
    let outcome = ws_assets::replace(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "tiles.preview.a".into(),
            input: ws_assets::ReplaceInput::Image(edited),
        },
    )
    .unwrap();
    assert_eq!(outcome.approximated_pixels, 0);
    let re_rendered =
        ws_assets::render_tiles(&outcome.map, &cm, &outcome.rom, "tiles.preview.a").unwrap();
    assert_eq!(&re_rendered.rgba[0..4], &[0x00, 0x00, 0xff, 0xff]);
    assert_eq!(&re_rendered.rgba[4..8], &[0xff, 0x00, 0x00, 0xff]);
}

#[test]
fn tile_usage_reports_shared_and_unique_tiles_for_ws_word_and_index12_flip() {
    let mut rom = vec![0u8; 65536];
    // 2x2 ws-word tilemap: cells = [tile 5, tile 1, tile 5 (hflip), tile 2]
    let ws_words: [u16; 4] = [5, 1, 5 | 0x4000, 2];
    let ws_off = 0x100usize;
    for (i, w) in ws_words.iter().enumerate() {
        rom[ws_off + i * 2..ws_off + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
    }
    // 2x2 index12-flip tilemap: cells = [0x300, 0x300 | vflip, 0x301, 0x300 | hflip]
    let i12_words: [u16; 4] = [0x0300, 0x8300, 0x0301, 0x4300];
    let i12_off = 0x200usize;
    for (i, w) in i12_words.iter().enumerate() {
        rom[i12_off + i * 2..i12_off + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
    }

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "tm.ws_word",
                "offset": ws_off,
                "size": 8,
                "status": "mapped",
                "format_id": "ws.tilemap.ws-word",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tilemap",
                    "params": {
                        "format": { "width": 2, "height": 2, "entry": "ws-word" }
                    }
                }
            },
            {
                "id": "tm.index12",
                "offset": i12_off,
                "size": 8,
                "status": "mapped",
                "format_id": "ws.tilemap.index12-flip",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tilemap",
                    "params": {
                        "format": { "width": 2, "height": 2, "entry": "index12-flip" }
                    }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();

    let u1 = ws_assets::tile_usage(&map, &cm, &rom, "tm.ws_word").unwrap();
    assert_eq!(u1.total_cells, 4);
    assert_eq!(u1.shared_count, 1);
    assert_eq!(u1.unique_count, 2);
    assert_eq!(u1.shared_tiles[0].tile, 5);
    assert_eq!(u1.shared_tiles[0].count, 2);
    assert_eq!(
        u1.shared_tiles[0].cells,
        vec![
            ws_assets::TileCellPos { col: 0, row: 0 },
            ws_assets::TileCellPos { col: 0, row: 1 },
        ]
    );
    assert_eq!(u1.unique_tiles[0].tile, 1);
    assert_eq!(u1.unique_tiles[1].tile, 2);

    let u2 = ws_assets::tile_usage(&map, &cm, &rom, "tm.index12").unwrap();
    assert_eq!(u2.shared_count, 1);
    assert_eq!(u2.unique_count, 1);
    assert_eq!(u2.shared_tiles[0].tile, 0x300);
    assert_eq!(u2.shared_tiles[0].count, 3);
    assert_eq!(u2.unique_tiles[0].tile, 0x301);
    assert_eq!(
        u2.unique_tiles[0].cells,
        vec![ws_assets::TileCellPos { col: 0, row: 1 }]
    );
}

#[test]
fn upright_vertical_rom_extract_and_replace_batch_round_trip() {
    let mut rom = vec![0u8; 65536];
    // Set WonderSwan header flags byte (offset len - 4) bit 0 = 1 => Vertical orientation.
    let rom_len = rom.len();
    // Minimal valid WonderSwan footer with vertical orientation bit set.
    rom[rom_len - 16] = 0xea;
    rom[rom_len - 9] = 0x01; // color
    let flags_off = rom_len - 4;
    rom[flags_off] = 0x01;
    // Set valid ROM size byte (0x02 = 512 KiB, or 0x00 = 128 KiB) & checksum.
    rom[rom_len - 6] = 0x00;
    // Two 4bpp planar tiles (width=2 => 16x8 native; 8x16 upright).
    let tiles_off = 0x100usize;
    rom[tiles_off] = 0x80; // pixel (0,0) = color 1
    rom[tiles_off + 32 + 28] = 0x01; // tile 1 pixel (7,7) = color 1
                                     // Palette asset (32 bytes, rgb444): should NOT be rotated by --upright.
    let pal_off = 0x200usize;
    rom[pal_off..pal_off + 2].copy_from_slice(&0x0000u16.to_le_bytes());
    rom[pal_off + 2..pal_off + 4].copy_from_slice(&0x0f00u16.to_le_bytes());
    rom[pal_off + 4..pal_off + 6].copy_from_slice(&0x00f0u16.to_le_bytes());
    ws_assets::fix_checksum(&mut rom).unwrap();
    assert!(ws_assets::is_vertical_rom(&rom));

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "pal.main",
                "offset": pal_off,
                "size": 32,
                "status": "mapped",
                "format_id": "ws.palette.rgb444",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "palette",
                    "params": { "format": { "palette_format": "rgb444" } }
                }
            },
            {
                "id": "tiles.vert",
                "offset": tiles_off,
                "size": 64,
                "status": "mapped",
                "format_id": "ws.tiles.4bpp-planar",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tiles",
                    "relations": { "palette": "pal.main" },
                    "params": { "format": { "bpp": 4, "layout": "planar", "width": 2 } }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();

    let ext = ws_assets::extract_with(
        &map,
        &cm,
        &rom,
        &ws_assets::ExtractOptions { upright: true },
    )
    .unwrap();
    assert_eq!(ext.failures, 0);
    assert_eq!(ext.index["upright_rotated"], serde_json::json!(true));

    let tiles_img = ext
        .files
        .iter()
        .find_map(|(n, f)| match (n.as_str(), f) {
            ("tiles.vert.png", ws_assets::ExtractedFile::Image(img)) => Some(img.clone()),
            _ => None,
        })
        .unwrap();
    // Native 16x8 rotated 90° CCW -> 8x16.
    assert_eq!((tiles_img.width, tiles_img.height), (8, 16));

    let pal_img = ext
        .files
        .iter()
        .find_map(|(n, f)| match (n.as_str(), f) {
            ("pal.main.png", ws_assets::ExtractedFile::Image(img)) => Some(img.clone()),
            _ => None,
        })
        .unwrap();
    // Palette swatch stays 128x8 (NOT rotated).
    assert_eq!((pal_img.width, pal_img.height), (128, 8));

    // Edit upright image: set pixel (0, 15) (which corresponds to native (0, 0)) to color 2 (#00ff00).
    let mut edited = tiles_img.clone();
    let at = (15 * edited.width as usize) * 4;
    edited.rgba[at..at + 4].copy_from_slice(&[0x00, 0xff, 0x00, 0xff]);

    let batch = ws_assets::replace_batch_with(
        &map,
        &cm,
        &rom,
        &[
            ws_assets::BatchReplacement {
                id: "tiles.vert".into(),
                input: ws_assets::ReplaceInput::Image(edited),
                upright: true,
            },
            ws_assets::BatchReplacement {
                id: "pal.main".into(),
                input: ws_assets::ReplaceInput::Image(pal_img),
                upright: true,
            },
        ],
        &ws_assets::ReplaceOptions::default(),
    )
    .unwrap();
    assert_eq!(batch.entries.len(), 2);
    assert_eq!(batch.entries[0].id, "tiles.vert");
    assert_eq!(batch.entries[0].old_bytes, 64);
    assert_eq!(batch.entries[0].new_bytes, 64);
    assert_eq!(batch.entries[0].delta_bytes, 0);
    assert_eq!(batch.approximated_pixels, 0);
    // Verify footer checksum is valid on output ROM.
    let hdr = ws_rom::Header::parse(&batch.rom).unwrap();
    assert_eq!(hdr.checksum, batch.checksum);
    // Verify native (0, 0) is now color 2 (plane 1 = 0x80, plane 0 = 0x00).
    assert_eq!(batch.rom[tiles_off], 0x00);
    assert_eq!(batch.rom[tiles_off + 1], 0x80);
}

#[test]
fn lzs2_asset_replace_and_batch_round_trip() {
    let mut rom = vec![0u8; 65536];
    let original = b"HELLO_WORLD_HELLO_WORLD_HELLO_WORLD_0123456789";
    let encoded = ws_compress::lzs2::encode(original).unwrap();
    let off = 0x200usize;
    rom[off..off + encoded.len()].copy_from_slice(&encoded);
    ws_assets::fix_checksum(&mut rom).unwrap();

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "blob.lzs2",
                "offset": off,
                "size": encoded.len(),
                "status": "mapped",
                "format_id": "ws.codec.lzs2",
                "mapping": {
                    "kind": "compressed",
                    "codec": "ws.codec.lzs2",
                    "inner_format": "other"
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();

    // Replace with a compressible payload that fits in-place.
    let updated = b"AAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBCCCCCCCCCCCCCCCC";
    let outcome = ws_assets::replace_with(
        &map,
        &cm,
        &rom,
        &ws_assets::Replacement {
            id: "blob.lzs2".into(),
            input: ws_assets::ReplaceInput::Bytes(updated.to_vec()),
        },
        &ws_assets::ReplaceOptions::default(),
    )
    .unwrap();

    let decoded = ws_assets::decode_asset(&outcome.map, &cm, &outcome.rom, "blob.lzs2").unwrap();
    assert_eq!(decoded.decoded, updated);
    assert_eq!(&outcome.rom[off..off + 4], b"LZS2");

    // Batch replace also works on ws.codec.lzs2.
    let updated2 = b"ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ";
    let batch = ws_assets::replace_batch_with(
        &outcome.map,
        &cm,
        &outcome.rom,
        &[ws_assets::BatchReplacement {
            id: "blob.lzs2".into(),
            input: ws_assets::ReplaceInput::Bytes(updated2.to_vec()),
            upright: false,
        }],
        &ws_assets::ReplaceOptions::default(),
    )
    .unwrap();
    let decoded2 = ws_assets::decode_asset(&batch.map, &cm, &batch.rom, "blob.lzs2").unwrap();
    assert_eq!(decoded2.decoded, updated2);
}

#[test]
fn tile_usage_with_upright_rotates_vertical_rom_coordinates_ccw() {
    let mut rom = vec![0u8; 65536];
    let rom_len = rom.len();
    // Minimal valid WonderSwan footer with vertical orientation bit set.
    rom[rom_len - 16] = 0xea;
    rom[rom_len - 9] = 0x01;
    rom[rom_len - 4] = 0x01; // Vertical
    rom[rom_len - 6] = 0x00;

    // 3x2 native tilemap:
    // row 0: [tile 10 (0,0), tile 20 (1,0), tile 30 (2,0)]
    // row 1: [tile 40 (0,1), tile 10 (1,1), tile 50 (2,1)]
    let tm_off = 0x100usize;
    let words: [u16; 6] = [10, 20, 30, 40, 10, 50];
    for (i, w) in words.iter().enumerate() {
        rom[tm_off + i * 2..tm_off + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
    }
    ws_assets::fix_checksum(&mut rom).unwrap();

    let doc = serde_json::json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "tm.vert",
                "offset": tm_off,
                "size": 12,
                "status": "mapped",
                "format_id": "ws.tilemap.ws-word",
                "mapping": {
                    "kind": "raw-image",
                    "inner_format": "tilemap",
                    "params": {
                        "format": { "width": 3, "height": 2, "entry": "ws-word" }
                    }
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let map = loaded.to_asset_map().unwrap();
    let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();

    let native = ws_assets::tile_usage_with(&map, &cm, &rom, "tm.vert", false).unwrap();
    assert!(!native.upright_rotated);
    assert_eq!((native.width, native.height), (3, 2));
    assert_eq!(
        native.shared_tiles[0].cells,
        vec![
            ws_assets::TileCellPos { col: 0, row: 0 },
            ws_assets::TileCellPos { col: 1, row: 1 },
        ]
    );

    // 90° CCW transforms (col, row) -> (row, width - 1 - col) on a 2x3 upright grid:
    // (0, 0) -> (0, 2)
    // (1, 1) -> (1, 1)
    // (2, 0) -> (0, 0) (tile 30)
    // (0, 1) -> (1, 2) (tile 40)
    let upright = ws_assets::tile_usage_with(&map, &cm, &rom, "tm.vert", true).unwrap();
    assert!(upright.upright_rotated);
    assert_eq!((upright.width, upright.height), (2, 3));
    assert_eq!(
        upright.shared_tiles[0].cells,
        vec![
            ws_assets::TileCellPos { col: 1, row: 1 },
            ws_assets::TileCellPos { col: 0, row: 2 },
        ]
    );
    let t30 = upright.unique_tiles.iter().find(|e| e.tile == 30).unwrap();
    assert_eq!(t30.cells, vec![ws_assets::TileCellPos { col: 0, row: 0 }]);
    let t40 = upright.unique_tiles.iter().find(|e| e.tile == 40).unwrap();
    assert_eq!(t40.cells, vec![ws_assets::TileCellPos { col: 1, row: 2 }]);
}

#[test]
fn reference_bank_and_datatable_or_other_format_ids_round_trip() {
    let mut rom = vec![0u8; 4096];
    rom[0x100..0x110].copy_from_slice(&[0x41; 16]);
    rom[0x200..0x208].copy_from_slice(&[0x42; 8]);
    rom[0x300..0x308].copy_from_slice(&[0x43; 8]);
    rom[0x0020..0x0022].copy_from_slice(&0x0100u16.to_le_bytes());

    let fk_doc = json!({
        "schema": FORMATKIT_SCHEMA,
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "custom.table",
                "offset": 0x100,
                "size": 16,
                "status": "mapped",
                "format_id": "ws.custom.table",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "table"
                },
                "references": [{
                    "at": 0x20,
                    "width": 2,
                    "endian": "le",
                    "form": "linear",
                    "bank": 5
                }]
            },
            {
                "id": "table.with.text_id",
                "offset": 0x200,
                "size": 8,
                "status": "mapped",
                "format_id": "ws.text.custom",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "table"
                }
            },
            {
                "id": "other.custom",
                "offset": 0x300,
                "size": 8,
                "status": "mapped",
                "format_id": "ws.custom.blob",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "other"
                }
            }
        ]
    });

    let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(&fk_doc).unwrap()).unwrap();
    let v1_map = loaded.to_asset_map().unwrap();

    let table = v1_map.asset("custom.table").unwrap();
    assert_eq!(table.kind, ws_assets::Kind::DataTable);
    assert_eq!(table.format_id.as_deref(), Some("ws.custom.table"));
    assert_eq!(table.references.len(), 1);
    assert_eq!(table.references[0].bank, Some(ws_assets::map::Num(5)));

    let text_table = v1_map.asset("table.with.text_id").unwrap();
    assert_eq!(text_table.kind, ws_assets::Kind::DataTable);
    assert_eq!(text_table.format_id.as_deref(), Some("ws.text.custom"));

    let other = v1_map.asset("other.custom").unwrap();
    assert_eq!(other.kind, ws_assets::Kind::Other);
    assert_eq!(other.format_id.as_deref(), Some("ws.custom.blob"));

    // Round-trip back to formatkit.asset-map.v1 preserves bank, kind, opaque_class, and format_id.
    let re_fk = to_formatkit_v1(&v1_map, &rom).unwrap();
    let e0 = re_fk
        .entries
        .iter()
        .find(|e| e.id == "custom.table")
        .unwrap();
    assert_eq!(e0.format_id.as_deref(), Some("ws.custom.table"));
    assert_eq!(
        e0.mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Table)
    );
    assert_eq!(e0.references[0].bank, Some(5));

    let e1 = re_fk
        .entries
        .iter()
        .find(|e| e.id == "table.with.text_id")
        .unwrap();
    assert_eq!(e1.format_id.as_deref(), Some("ws.text.custom"));
    assert_eq!(
        e1.mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Table)
    );

    let e2 = re_fk
        .entries
        .iter()
        .find(|e| e.id == "other.custom")
        .unwrap();
    assert_eq!(e2.format_id.as_deref(), Some("ws.custom.blob"));
    assert_eq!(
        e2.mapping.as_ref().unwrap().opaque_class,
        Some(FormatkitOpaqueClass::Other)
    );
}

#[test]
fn packed_wave_stream_preserves_binary_and_previews_low_nibble_first() {
    let rom = [0xf0, 0x81, 0x23, 0x45, 0x67, 0x9a, 0xbc, 0xde];
    let mut doc = json!({
        "schema": FORMATKIT_SCHEMA, "schema_version": ws_assets::FORMATKIT_SCHEMA_VERSION,
        "kit": "swankit",
        "media": {"kind":"flat-rom","fingerprint":{"rom_sha256":sha256_hex(&rom)},"total_bytes":rom.len()},
        "entries": [{"id":"clip","offset":0,"size":rom.len(),"sha256":sha256_hex(&rom),
            "status":"mapped","format_id":"ws.audio.sfx","verified":true,
            "mapping":{"kind":"raw-audio","inner_format":"ws.sound.wave-stream-pcm",
                "params":{"encoding":"pcm-u4-packed"}}}]
    });
    let render = |doc: &Value| {
        let loaded = LoadedAssetMap::from_json(&serde_json::to_vec(doc).unwrap()).unwrap();
        let map = loaded.to_asset_map().unwrap();
        assert_eq!(
            map.asset("clip").unwrap().kind,
            ws_assets::Kind::SoundEffect
        );
        let cm = Charmaps::load(&map, |_| unreachable!()).unwrap();
        let ext = extract(&map, &cm, &rom).unwrap();
        assert_eq!(ext.failures, 0, "{}", ext.index);
        assert!(ext
            .files
            .iter()
            .any(|(name, file)| name.ends_with("clip.bin")
                && matches!(file, ws_assets::ExtractedFile::Bytes(v) if v == &rom)));
        ext.files.into_iter().find_map(|(name, file)| match file {
            ws_assets::ExtractedFile::Bytes(v) if name.ends_with("clip.wav") => Some(v),
            _ => None,
        })
    };
    let wav = render(&doc).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[22..24], &1u16.to_le_bytes());
    assert_eq!(&wav[24..28], &12000u32.to_le_bytes());
    assert_eq!(&wav[34..36], &16u16.to_le_bytes());
    let samples: Vec<_> = [0i16, 15, 1, 8, 3, 2, 5, 4, 7, 6, 10, 9, 12, 11, 14, 13]
        .into_iter()
        .flat_map(|n| ((n - 8) * 4096).to_le_bytes())
        .collect();
    assert_eq!(&wav[44..], samples);
    for key in ["inner_format", "params"] {
        let mut generic = doc.clone();
        generic["entries"][0]["mapping"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert!(render(&generic).is_none());
    }
    doc["entries"][0]["mapping"]["params"]["format"] = json!({"sample_format":"s8"});
    assert!(render(&doc).is_none());
}
