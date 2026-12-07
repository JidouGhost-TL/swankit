//! First-class `ws.data.schema` support backed by `formatkit-schema`
//! (`formatkit.schema/1`): strict schema validation, verification with
//! bit-exact no-op patch checks, structured JSON decoding, and byte-preserving
//! JSON/edit-list patching.
use crate::malformed;
use crate::map::Asset;
use formatkit_core::Result;
use formatkit_schema::{FieldEdit, NoopHooks, SchemaDoc, Value as SchemaValue, VerificationReport};
use serde_json::Value as JsonValue;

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
/// 2. `formatkit_schema::verify(&doc, decoded, &NoopHooks)` reports `ok == true`.
/// 3. `formatkit_schema::decode(&doc, decoded, &NoopHooks)` succeeds.
/// 4. Bit-exact no-op `formatkit_schema::patch(&doc, decoded, &[], &NoopHooks) == decoded`.
pub fn verify_schema_data(asset: &Asset, decoded: &[u8]) -> Result<VerificationReport> {
    let doc = parse_schema(asset)?;
    let report = formatkit_schema::verify(&doc, decoded, &NoopHooks);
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
    let _decoded_doc = formatkit_schema::decode(&doc, decoded, &NoopHooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` decode failed: {e}",
            asset.id, doc.id
        ))
    })?;
    let noop = formatkit_schema::patch(&doc, decoded, &[], &NoopHooks).map_err(|e| {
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
    let doc = parse_schema(asset)?;
    let decoded_doc = formatkit_schema::decode(&doc, decoded, &NoopHooks).map_err(|e| {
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
/// `{"bytes": [u8, ...]}` or raw byte arrays when appropriate.
fn json_to_schema_edit_value(val: &JsonValue) -> SchemaValue {
    SchemaValue::from_json(val)
}

fn is_text_entry_object(v: &JsonValue) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 2 && m.contains_key("raw") && m.contains_key("text"))
}

fn is_flags_object(v: &JsonValue) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 2 && m.contains_key("raw") && m.contains_key("active"))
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

/// Diff `edited` (a full or partial decoded value JSON) against `orig` (the
/// decoded `Value::to_json()` of the original bytes) to synthesize minimal
/// [`FieldEdit`]s while conserving all untouched bytes.
fn collect_value_edits(
    prefix: &str,
    orig: &JsonValue,
    edited: &JsonValue,
    asset_id: &str,
    out: &mut Vec<FieldEdit>,
) -> Result<()> {
    if orig == edited {
        return Ok(());
    }
    // Special composite value shapes produced by `Value::to_json()`.
    if is_text_entry_object(orig) {
        if let Some(s) = edited.as_str() {
            out.push(FieldEdit::new(prefix, SchemaValue::String(s.to_owned())));
            return Ok(());
        }
        if let Some(m) = edited.as_object() {
            if let Some(JsonValue::String(s)) = m.get("text") {
                if orig.get("text") != Some(&JsonValue::String(s.clone())) {
                    out.push(FieldEdit::new(prefix, SchemaValue::String(s.clone())));
                    return Ok(());
                }
            }
            if let Some(JsonValue::Array(arr)) = m.get("raw") {
                if is_byte_array(arr) && orig.get("raw") != Some(&JsonValue::Array(arr.clone())) {
                    out.push(FieldEdit::new(
                        prefix,
                        SchemaValue::Bytes(json_to_bytes(arr)),
                    ));
                    return Ok(());
                }
            }
        }
        return Err(malformed(format!(
            "{asset_id}: unsupported replacement for text entry `{prefix}`"
        )));
    }
    if is_flags_object(orig) {
        if let Some(u) = edited.as_u64() {
            out.push(FieldEdit::new(prefix, SchemaValue::UInt(u)));
            return Ok(());
        }
        if let Some(m) = edited.as_object() {
            if let Some(raw_val) = m.get("raw") {
                if let Some(u) = raw_val.as_u64() {
                    out.push(FieldEdit::new(prefix, SchemaValue::UInt(u)));
                    return Ok(());
                }
            }
        }
        return Err(malformed(format!(
            "{asset_id}: unsupported replacement for bitflags `{prefix}`"
        )));
    }

    match (orig, edited) {
        (JsonValue::Object(orig_map), JsonValue::Object(edit_map)) => {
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
        (JsonValue::Array(orig_arr), JsonValue::Array(edit_arr)) => {
            if is_indexed_collection_key(prefix) {
                if edit_arr.len() != orig_arr.len() {
                    return Err(malformed(format!(
                        "{asset_id}: `{prefix}` length mismatch ({} vs original {})",
                        edit_arr.len(),
                        orig_arr.len()
                    )));
                }
                for (i, (ov, nv)) in orig_arr.iter().zip(edit_arr.iter()).enumerate() {
                    if ov == nv {
                        continue;
                    }
                    let elem_path = format!("{prefix}[{i}]");
                    collect_value_edits(&elem_path, ov, nv, asset_id, out)?;
                }
                Ok(())
            } else if is_byte_array(orig_arr) && is_byte_array(edit_arr) {
                out.push(FieldEdit::new(
                    prefix,
                    SchemaValue::Bytes(json_to_bytes(edit_arr)),
                ));
                Ok(())
            } else {
                out.push(FieldEdit::new(prefix, SchemaValue::from_json(edited)));
                Ok(())
            }
        }
        _ => {
            if prefix.is_empty() {
                return Err(malformed(format!(
                    "{asset_id}: replacement JSON root does not match decoded schema structure"
                )));
            }
            out.push(FieldEdit::new(prefix, SchemaValue::from_json(edited)));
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
    let doc = parse_schema(asset)?;
    let edits = if let Some(arr) = input.as_array() {
        parse_edit_list(arr, &asset.id)?
    } else if let Some(obj) = input.as_object() {
        if obj.len() == 1 && obj.get("edits").is_some_and(JsonValue::is_array) {
            parse_edit_list(
                obj.get("edits").and_then(JsonValue::as_array).unwrap(),
                &asset.id,
            )?
        } else {
            let decoded_doc = formatkit_schema::decode(&doc, old, &NoopHooks).map_err(|e| {
                malformed(format!(
                    "{}: schema `{}` decode failed before patch: {e}",
                    asset.id, doc.id
                ))
            })?;
            let orig_json = decoded_doc.value.to_json();
            let mut diff_edits = Vec::new();
            collect_value_edits("", &orig_json, input, &asset.id, &mut diff_edits)?;
            diff_edits
        }
    } else {
        return Err(malformed(format!(
            "{}: schema replacement JSON must be an edit array or JSON object",
            asset.id
        )));
    };

    formatkit_schema::patch(&doc, old, &edits, &NoopHooks).map_err(|e| {
        malformed(format!(
            "{}: schema `{}` patch failed: {e}",
            asset.id, doc.id
        ))
    })
}
