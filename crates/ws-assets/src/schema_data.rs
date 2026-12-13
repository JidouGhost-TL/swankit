//! First-class `ws.data.schema` support backed by `formatkit-schema`
//! (`formatkit.schema/1`): strict schema validation, verification with
//! bit-exact no-op patch checks, structured JSON decoding, and byte-preserving
//! JSON/edit-list patching.
use crate::malformed;
use crate::map::Asset;
use crate::text::Charmaps;
use formatkit_core::{DigestProvider, Error as CoreError, Result};
use formatkit_layout::Charmap;
use formatkit_schema::{
    FieldEdit, SchemaDoc, SchemaHooks, Value as SchemaValue, VerificationReport,
};
use serde_json::Value as JsonValue;
use sha2::Digest as _;

#[derive(Debug, Default, Clone, Copy)]
struct WsAssetDigestProvider;

impl DigestProvider for WsAssetDigestProvider {
    fn digest(&self, algorithm: &str, data: &[u8]) -> Result<Vec<u8>> {
        match algorithm.to_ascii_lowercase().as_str() {
            "sha256" | "sha-256" => Ok(sha2::Sha256::digest(data).to_vec()),
            "sha384" | "sha-384" => Ok(sha2::Sha384::digest(data).to_vec()),
            "sha512" | "sha-512" => Ok(sha2::Sha512::digest(data).to_vec()),
            other => Err(CoreError::Unsupported(format!(
                "digest algorithm `{other}`"
            ))),
        }
    }
}

struct WsAssetSchemaHooks<'a> {
    digest: WsAssetDigestProvider,
    charmaps: Option<&'a Charmaps>,
}

impl<'a> WsAssetSchemaHooks<'a> {
    fn new(charmaps: Option<&'a Charmaps>) -> Self {
        Self {
            digest: WsAssetDigestProvider,
            charmaps,
        }
    }
}

impl SchemaHooks for WsAssetSchemaHooks<'_> {
    fn digest_provider(&self) -> Option<&dyn DigestProvider> {
        Some(&self.digest)
    }

    fn charmap(&self, name: &str) -> Option<&Charmap> {
        self.charmaps.and_then(|maps| maps.shared(name))
    }
}

/// Whether `asset` carries an inline `formatkit.schema/1` schema document.
pub fn is_schema_data(asset: &Asset) -> bool {
    asset.format.schema.is_some()
}

/// Deserialize and validate `asset.format.schema` as a strict `formatkit.schema/1`
/// [`SchemaDoc`] (`deny_unknown_fields`).
pub fn parse_schema(asset: &Asset) -> Result<SchemaDoc> {
    let raw = asset
        .format
        .schema
        .as_ref()
        .ok_or_else(|| malformed(format!("{}: missing format.schema", asset.id)))?;
    serde_json::from_value::<SchemaDoc>(raw.clone()).map_err(|e| {
        malformed(format!(
            "{}: invalid formatkit.schema/1 schema: {e}",
            asset.id
        ))
    })
}

/// Verify `decoded` against `asset.format.schema`:
/// 1. Strict `SchemaDoc` deserialization (`deny_unknown_fields`).
/// 2. `formatkit_schema::verify(&doc, decoded, &hooks)` reports `ok == true`.
/// 3. `formatkit_schema::decode(&doc, decoded, &hooks)` succeeds.
/// 4. Bit-exact no-op `formatkit_schema::patch(&doc, decoded, &[], &hooks) == decoded`.
pub fn verify_schema_data(asset: &Asset, decoded: &[u8]) -> Result<VerificationReport> {
    verify_schema_data_with_charmaps(asset, decoded, None)
}

/// Verify `decoded` against `asset.format.schema` with named charmap hooks from `charmaps`.
pub fn verify_schema_data_with_charmaps(
    asset: &Asset,
    decoded: &[u8],
    charmaps: Option<&Charmaps>,
) -> Result<VerificationReport> {
    let doc = parse_schema(asset)?;
    let hooks = WsAssetSchemaHooks::new(charmaps);
    let report = formatkit_schema::verify(&doc, decoded, &hooks);
    if !report.ok {
        let summary = report
            .issues
            .iter()
            .take(5)
            .map(|i| match &i.path {
                Some(p) => format!("[{}] {}: {}", i.category, p, i.message),
                None => format!("[{}] {}", i.category, i.message),
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(malformed(format!(
            "{}: schema `{}` verification failed ({} issue(s)): {}",
            asset.id,
            doc.id,
            report.issues.len(),
            summary
        )));
    }
    let _decoded_doc = formatkit_schema::decode(&doc, decoded, &hooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` decode failed: {e}",
            asset.id, doc.id
        ))
    })?;
    let noop = formatkit_schema::patch(&doc, decoded, &[], &hooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` no-op patch failed: {e}",
            asset.id, doc.id
        ))
    })?;
    if noop != decoded {
        return Err(malformed(format!(
            "{}: schema `{}` no-op patch was not bit-exact ({} vs {} bytes)",
            asset.id,
            doc.id,
            noop.len(),
            decoded.len()
        )));
    }
    Ok(report)
}

/// Decode `decoded` via `asset.format.schema`, returning `(schema_id, json_value, claimed_bytes)`.
pub fn decode_schema_json(asset: &Asset, decoded: &[u8]) -> Result<(String, JsonValue, usize)> {
    decode_schema_json_with_charmaps(asset, decoded, None)
}

/// Decode `decoded` via `asset.format.schema` with named charmap hooks from `charmaps`.
pub fn decode_schema_json_with_charmaps(
    asset: &Asset,
    decoded: &[u8],
    charmaps: Option<&Charmaps>,
) -> Result<(String, JsonValue, usize)> {
    let doc = parse_schema(asset)?;
    let hooks = WsAssetSchemaHooks::new(charmaps);
    let decoded_doc = formatkit_schema::decode(&doc, decoded, &hooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` decode failed: {e}",
            asset.id, doc.id
        ))
    })?;
    let claimed_bytes: usize = decoded_doc
        .claimed_ranges
        .iter()
        .map(|r| usize::try_from(r.length).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add);
    Ok((doc.id, decoded_doc.value.to_json(), claimed_bytes))
}

fn parse_edit_list(items: &[JsonValue], asset_id: &str) -> Result<Vec<FieldEdit>> {
    let mut edits = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| {
            malformed(format!(
                "{asset_id}: edit[{idx}] must be an object with `path` and `value`"
            ))
        })?;
        let path = obj
            .get("path")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                malformed(format!(
                    "{asset_id}: edit[{idx}].path must be a non-empty string"
                ))
            })?;
        let val = obj
            .get("value")
            .ok_or_else(|| malformed(format!("{asset_id}: edit[{idx}] missing `value`")))?;
        let schema_val = json_to_schema_edit_value(val);
        edits.push(FieldEdit::new(path, schema_val));
    }
    Ok(edits)
}

/// Convert a JSON value into a `formatkit_schema::Value`, decoding explicit
/// `{"bytes": [u8, ...]}` objects into [`SchemaValue::Bytes`].
fn json_to_schema_edit_value(val: &JsonValue) -> SchemaValue {
    if let Some(obj) = val.as_object() {
        if obj.len() == 1 {
            if let Some(JsonValue::Array(arr)) = obj.get("bytes") {
                if is_byte_array(arr) {
                    return SchemaValue::Bytes(json_to_bytes(arr));
                }
            }
        }
    }
    SchemaValue::from_json(val)
}

fn is_byte_array(items: &[JsonValue]) -> bool {
    items
        .iter()
        .all(|v| v.as_u64().is_some_and(|n| n <= u64::from(u8::MAX)))
}

fn json_to_bytes(items: &[JsonValue]) -> Vec<u8> {
    items
        .iter()
        .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
        .collect()
}

fn is_indexed_collection_key(prefix: &str) -> bool {
    let tail = prefix.rsplit('.').next().unwrap_or(prefix);
    matches!(tail, "rows" | "lut" | "entries" | "records")
}

/// Diff `edited` (a full or partial decoded value JSON) directly against `orig`
/// (the decoded [`SchemaValue`] of the original bytes) to synthesize minimal
/// [`FieldEdit`]s while conserving all untouched bytes and preserving exact
/// schema value types (`Bytes` vs `Array`, `TextEntry`, `Flags`, etc.).
fn collect_value_edits(
    prefix: &str,
    orig: &SchemaValue,
    edited: &JsonValue,
    asset_id: &str,
    out: &mut Vec<FieldEdit>,
) -> Result<()> {
    match orig {
        SchemaValue::TextEntry { raw, text } => {
            if let Some(s) = edited.as_str() {
                if text.as_deref() != Some(s) {
                    out.push(FieldEdit::new(prefix, SchemaValue::String(s.to_owned())));
                }
                return Ok(());
            }
            if let Some(m) = edited.as_object() {
                let mut recognized = false;
                if let Some(text_val) = m.get("text") {
                    recognized = true;
                    if let Some(s) = text_val.as_str() {
                        if text.as_deref() != Some(s) {
                            out.push(FieldEdit::new(prefix, SchemaValue::String(s.to_owned())));
                            return Ok(());
                        }
                    } else if text_val.is_null() && text.is_none() {
                        // unchanged null text
                    } else {
                        return Err(malformed(format!(
                            "{asset_id}: unsupported replacement for text entry `{prefix}`"
                        )));
                    }
                }
                if let Some(JsonValue::Array(arr)) = m.get("raw") {
                    if is_byte_array(arr) {
                        recognized = true;
                        let new_raw = json_to_bytes(arr);
                        if new_raw != *raw {
                            out.push(FieldEdit::new(prefix, SchemaValue::Bytes(new_raw)));
                            return Ok(());
                        }
                    }
                }
                if recognized {
                    return Ok(());
                }
            }
            Err(malformed(format!(
                "{asset_id}: unsupported replacement for text entry `{prefix}`"
            )))
        }
        SchemaValue::Flags { raw, .. } => {
            if let Some(u) = edited.as_u64() {
                if u != *raw {
                    out.push(FieldEdit::new(prefix, SchemaValue::UInt(u)));
                }
                return Ok(());
            }
            if let Some(m) = edited.as_object() {
                if let Some(u) = m.get("raw").and_then(JsonValue::as_u64) {
                    if u != *raw {
                        out.push(FieldEdit::new(prefix, SchemaValue::UInt(u)));
                    }
                    return Ok(());
                }
            }
            Err(malformed(format!(
                "{asset_id}: unsupported replacement for bitflags `{prefix}`"
            )))
        }
        SchemaValue::Bytes(orig_bytes) => {
            let new_bytes = if let Some(arr) = edited.as_array() {
                if !is_byte_array(arr) {
                    return Err(malformed(format!(
                        "{asset_id}: byte array `{prefix}` contains values outside 0..=255"
                    )));
                }
                json_to_bytes(arr)
            } else if let Some(arr) = edited
                .as_object()
                .filter(|m| m.len() == 1)
                .and_then(|m| m.get("bytes"))
                .and_then(JsonValue::as_array)
            {
                if !is_byte_array(arr) {
                    return Err(malformed(format!(
                        "{asset_id}: byte array `{prefix}` contains values outside 0..=255"
                    )));
                }
                json_to_bytes(arr)
            } else {
                return Err(malformed(format!(
                    "{asset_id}: expected byte array for `{prefix}`"
                )));
            };
            if new_bytes != *orig_bytes {
                out.push(FieldEdit::new(prefix, SchemaValue::Bytes(new_bytes)));
            }
            Ok(())
        }
        SchemaValue::Object(orig_map) => {
            let Some(edit_map) = edited.as_object() else {
                return Err(malformed(format!(
                    "{asset_id}: replacement JSON at `{prefix}` does not match decoded object"
                )));
            };
            for (k, new_v) in edit_map {
                if k == "_variant" {
                    continue;
                }
                let Some(orig_v) = orig_map.get(k) else {
                    return Err(malformed(format!(
                        "{asset_id}: unknown field `{}` in schema replacement JSON",
                        if prefix.is_empty() {
                            k.clone()
                        } else {
                            format!("{prefix}.{k}")
                        }
                    )));
                };
                let child = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                collect_value_edits(&child, orig_v, new_v, asset_id, out)?;
            }
            Ok(())
        }
        SchemaValue::Array(orig_arr) => {
            let Some(edit_arr) = edited.as_array() else {
                return Err(malformed(format!(
                    "{asset_id}: expected array for `{prefix}`"
                )));
            };
            let has_composite_elems = orig_arr.iter().any(|v| {
                matches!(
                    v,
                    SchemaValue::Object(_)
                        | SchemaValue::TextEntry { .. }
                        | SchemaValue::Flags { .. }
                        | SchemaValue::Bytes(_)
                        | SchemaValue::Array(_)
                )
            });
            if has_composite_elems || is_indexed_collection_key(prefix) {
                if edit_arr.len() != orig_arr.len() {
                    return Err(malformed(format!(
                        "{asset_id}: `{prefix}` length mismatch ({} vs original {})",
                        edit_arr.len(),
                        orig_arr.len()
                    )));
                }
                for (i, (ov, nv)) in orig_arr.iter().zip(edit_arr.iter()).enumerate() {
                    let elem_path = format!("{prefix}[{i}]");
                    collect_value_edits(&elem_path, ov, nv, asset_id, out)?;
                }
                Ok(())
            } else {
                if orig.to_json() != *edited {
                    out.push(FieldEdit::new(prefix, SchemaValue::from_json(edited)));
                }
                Ok(())
            }
        }
        _ => {
            if prefix.is_empty() {
                return Err(malformed(format!(
                    "{asset_id}: replacement JSON root does not match decoded schema structure"
                )));
            }
            if orig.to_json() != *edited {
                out.push(FieldEdit::new(prefix, json_to_schema_edit_value(edited)));
            }
            Ok(())
        }
    }
}

/// Patch `old` bytes via `formatkit_schema::patch` using JSON input.
///
/// Accepts either:
/// - An explicit edit list: `[{"path": "rows[0].atk", "value": 99}, ...]`
/// - An edit-list wrapper: `{"edits": [{"path": "...", "value": ...}, ...]}`
/// - A full or partial decoded value JSON (matching `extract` output), which
///   is diffed against the decoded `old` bytes to emit minimal [`FieldEdit`]s
///   and preserve byte conservation on all untouched bytes.
pub fn patch_schema_json(asset: &Asset, old: &[u8], input: &JsonValue) -> Result<Vec<u8>> {
    patch_schema_json_with_charmaps(asset, old, input, None)
}

/// Patch `old` bytes via `formatkit_schema::patch` using JSON input and named charmap hooks.
pub fn patch_schema_json_with_charmaps(
    asset: &Asset,
    old: &[u8],
    input: &JsonValue,
    charmaps: Option<&Charmaps>,
) -> Result<Vec<u8>> {
    let doc = parse_schema(asset)?;
    let hooks = WsAssetSchemaHooks::new(charmaps);
    let edits = if let Some(arr) = input.as_array() {
        parse_edit_list(arr, &asset.id)?
    } else if let Some(obj) = input.as_object() {
        if obj.len() == 1 && obj.get("edits").is_some_and(JsonValue::is_array) {
            parse_edit_list(
                obj.get("edits").and_then(JsonValue::as_array).unwrap(),
                &asset.id,
            )?
        } else {
            let decoded_doc = formatkit_schema::decode(&doc, old, &hooks).map_err(|e| {
                malformed(format!(
                    "{}: schema `{}` decode failed before patch: {e}",
                    asset.id, doc.id
                ))
            })?;
            let mut diff_edits = Vec::new();
            collect_value_edits("", &decoded_doc.value, input, &asset.id, &mut diff_edits)?;
            diff_edits
        }
    } else {
        return Err(malformed(format!(
            "{}: schema replacement JSON must be an edit array or JSON object",
            asset.id
        )));
    };

    formatkit_schema::patch(&doc, old, &edits, &hooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` patch failed: {e}",
            asset.id, doc.id
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use formatkit_core::Endian;
    use formatkit_schema::{BodySpec, FieldSpec, FieldType, SchemaDoc};
    use serde_json::json;

    fn make_synthetic_asset(schema: &SchemaDoc) -> Asset {
        let schema_json = serde_json::to_value(schema).expect("serialize schema");
        serde_json::from_value(json!({
            "id": "synthetic.schema_data",
            "kind": "data-table",
            "offset": 0,
            "format": {
                "schema": schema_json
            }
        }))
        .expect("build synthetic asset")
    }

    #[test]
    fn patch_array_of_small_ints_bytes_and_custom_struct_array() {
        let schema = SchemaDoc::new(
            "synthetic.array_and_bytes",
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![
                    FieldSpec::new(
                        "small_u8_arr",
                        0,
                        FieldType::Array {
                            elem: Box::new(FieldType::U8),
                            count: 3,
                            stride: None,
                        },
                    ),
                    FieldSpec::new(
                        "small_u16_arr",
                        4,
                        FieldType::Array {
                            elem: Box::new(FieldType::U16),
                            count: 2,
                            stride: None,
                        },
                    ),
                    FieldSpec::new("raw_tag", 8, FieldType::Bytes { len: 4 }),
                    FieldSpec::new(
                        "units",
                        12,
                        FieldType::Array {
                            elem: Box::new(FieldType::Struct {
                                fields: vec![
                                    FieldSpec::new("hp", 0, FieldType::U16),
                                    FieldSpec::new("mp", 2, FieldType::U8),
                                ],
                                size: Some(4),
                            }),
                            count: 2,
                            stride: Some(4),
                        },
                    ),
                ],
            },
        );
        let asset = make_synthetic_asset(&schema);

        // 20-byte buffer:
        // [0..3]: small_u8_arr = [1, 2, 3], [3] = 0xAA (untouched gap)
        // [4..8]: small_u16_arr = [10, 20]
        // [8..12]: raw_tag = [0x11, 0x22, 0x33, 0x44]
        // [12..16]: units[0] = { hp: 100, mp: 5 }, [15] = 0xBB (untouched)
        // [16..20]: units[1] = { hp: 200, mp: 9 }, [19] = 0xCC (untouched)
        let mut orig = [0u8; 20];
        orig[0..3].copy_from_slice(&[1, 2, 3]);
        orig[3] = 0xAA;
        orig[4..6].copy_from_slice(&10u16.to_le_bytes());
        orig[6..8].copy_from_slice(&20u16.to_le_bytes());
        orig[8..12].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        orig[12..14].copy_from_slice(&100u16.to_le_bytes());
        orig[14] = 5;
        orig[15] = 0xBB;
        orig[16..18].copy_from_slice(&200u16.to_le_bytes());
        orig[18] = 9;
        orig[19] = 0xCC;

        // 1. Full/partial decoded JSON diff mode:
        //    - small_u8_arr & small_u16_arr have all elements <= 255 and must NOT be misclassified as Bytes.
        //    - raw_tag is Bytes and must be patched as Bytes.
        //    - units is an arbitrary array-of-struct key (not rows|lut|entries|records) and must recurse.
        let diff_input = json!({
            "small_u8_arr": [4, 5, 6],
            "small_u16_arr": [30, 40],
            "raw_tag": [0x55, 0x66, 0x77, 0x88],
            "units": [
                { "hp": 100, "mp": 5 },
                { "hp": 250, "mp": 9 }
            ]
        });
        let patched_diff = patch_schema_json(&asset, &orig, &diff_input).expect("diff patch");
        assert_eq!(&patched_diff[0..3], &[4, 5, 6]);
        assert_eq!(patched_diff[3], 0xAA);
        assert_eq!(u16::from_le_bytes([patched_diff[4], patched_diff[5]]), 30);
        assert_eq!(u16::from_le_bytes([patched_diff[6], patched_diff[7]]), 40);
        assert_eq!(&patched_diff[8..12], &[0x55, 0x66, 0x77, 0x88]);
        assert_eq!(
            u16::from_le_bytes([patched_diff[12], patched_diff[13]]),
            100
        );
        assert_eq!(patched_diff[15], 0xBB);
        assert_eq!(
            u16::from_le_bytes([patched_diff[16], patched_diff[17]]),
            250
        );
        assert_eq!(patched_diff[19], 0xCC);

        // 2. Edit-list mode:
        //    - Patch small_u8_arr / small_u16_arr (<= 255) as arrays.
        //    - Patch raw_tag via explicit {"bytes": [u8, ...]}.
        let edit_list = json!([
            { "path": "small_u8_arr", "value": [7, 8, 9] },
            { "path": "small_u16_arr", "value": [50, 60] },
            { "path": "raw_tag", "value": { "bytes": [0xDE, 0xAD, 0xBE, 0xEF] } }
        ]);
        let patched_list = patch_schema_json(&asset, &orig, &edit_list).expect("edit-list patch");
        assert_eq!(&patched_list[0..3], &[7, 8, 9]);
        assert_eq!(patched_list[3], 0xAA);
        assert_eq!(u16::from_le_bytes([patched_list[4], patched_list[5]]), 50);
        assert_eq!(u16::from_le_bytes([patched_list[6], patched_list[7]]), 60);
        assert_eq!(&patched_list[8..12], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(&patched_list[12..20], &orig[12..20]);
    }

    #[test]
    fn schema_hooks_support_sha256_digest_and_charmap() {
        use crate::map::AssetMap;
        use formatkit_schema::{
            ByteRange, ChecksumAlgorithm, ChecksumSpec, CoverageMode, TextEncoding,
        };
        use sha2::Digest as _;

        // Record: [0..8]: FixedString encoded via custom charmap `menu` (`"AB"`, 0xFF-terminated/padded)
        // [8..40]: 32-byte SHA-256 digest over [0..8].
        let mut schema = SchemaDoc::new(
            "synthetic.digest_and_charmap",
            Endian::Little,
            BodySpec::SparseFields {
                fields: vec![FieldSpec::new(
                    "label",
                    0,
                    FieldType::FixedString {
                        len: 8,
                        encoding: TextEncoding::Charmap {
                            name: "menu".into(),
                        },
                        pad: 0xff,
                        trim: true,
                        on_error: formatkit_schema::TextErrorPolicy::Strict,
                    },
                )],
            },
        );
        schema.coverage = CoverageMode::Sparse;
        schema.checksums = vec![ChecksumSpec {
            name: "label_sha256".into(),
            algorithm: ChecksumAlgorithm::Digest {
                algorithm: "sha256".into(),
                salt: None,
                salt_suffix: None,
                key: None,
            },
            covered_ranges: vec![ByteRange::new(0, 8)],
            stored_offset: 8,
            stored_width: 32,
            endian: None,
            zero_stored_field: false,
            xor_out: None,
            seed: None,
            condition: None,
        }];

        let mut buf = vec![0xffu8; 40];
        buf[0..3].copy_from_slice(&[0x10, 0x11, 0xff]); // "AB"
        let digest = sha2::Sha256::digest(&buf[0..8]);
        buf[8..40].copy_from_slice(&digest);

        let mut rom = vec![0u8; 0x1000];
        rom[0x100..0x100 + buf.len()].copy_from_slice(&buf);
        let sha = crate::sha256_hex(&rom);
        let map_json = serde_json::to_vec(&json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "charmaps": {
                "menu": {
                    "inline": {
                        "schema": "swankit-charmap/1",
                        "entries": [
                            { "bytes": "10", "text": "A" },
                            { "bytes": "11", "text": "B" },
                            { "bytes": "12", "text": "C" }
                        ],
                        "controls": [{ "code": 255, "ends": true }]
                    }
                }
            },
            "assets": [{
                "id": "digest_table",
                "kind": "data-table",
                "offset": "0x100",
                "length": buf.len(),
                "format": { "schema": serde_json::to_value(&schema).unwrap() }
            }]
        }))
        .unwrap();
        let map = AssetMap::from_json(&map_json).unwrap();
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();
        let asset = map.asset("digest_table").unwrap();

        let rep = verify_schema_data_with_charmaps(asset, &buf, Some(&charmaps)).unwrap();
        assert!(rep.ok);
        let (_, json_val, _) =
            decode_schema_json_with_charmaps(asset, &buf, Some(&charmaps)).unwrap();
        assert_eq!(json_val["label"], "AB");

        let patched = patch_schema_json_with_charmaps(
            asset,
            &buf,
            &json!([{ "path": "label", "value": "CB" }]),
            Some(&charmaps),
        )
        .unwrap();
        assert_eq!(patched[0..3], [0x12, 0x11, 0xff]);
        let new_digest = sha2::Sha256::digest(&patched[0..8]);
        assert_eq!(&patched[8..40], new_digest.as_slice());
        assert!(verify_schema_data_with_charmaps(asset, &patched, Some(&charmaps)).is_ok());

        // Unsupported digest still returns clean error via DigestProvider.
        let mut bad_buf = buf;
        bad_buf[8] ^= 0xff;
        assert!(verify_schema_data_with_charmaps(asset, &bad_buf, Some(&charmaps)).is_err());
    }
}
