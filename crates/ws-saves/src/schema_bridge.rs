//! Declarative bridge between `ws-saves` definitions and `formatkit-schema` (`formatkit.schema/1`).
//!
//! Provides:
//! - [`WsSaveHooks`]: [`SchemaHooks`] implementation for SHA-1/SHA-256 digests,
//!   reversible word/block transforms, custom charmaps (including the console
//!   internal EEPROM owner-name encoding), and context-aware validators.
//! - [`def_to_schema_doc`]: translates declarative `ws-saves` definitions
//!   (`fields`, `constraints`, `copy_groups`, `records`, `blocks`, and
//!   `fold`/`crc16` checksum bindings) into [`SchemaDoc`] (`CoverageMode::Sparse`).
//! - [`verify_via_schema`], [`decode_via_schema`], and [`patch_via_schema`]:
//!   schema-backed verification, decoding, and mirror-synchronized patching.

use crate::bad;
use crate::{Constraint, DecodeContext, Field, Format};
use formatkit_core::{
    bytes_at, checksum::Crc16Params, DigestProvider, Endian, Error as CoreError, Result,
};
use formatkit_layout::{
    decode_packed_bcd, encode_packed_bcd, Charmap, LayoutError, RuntimeFixedRecords,
};
use formatkit_schema::{
    BodySpec, Bounds, ByteRange, ChecksumAlgorithm, ChecksumSpec, CountSpec, CoverageMode,
    DecodedDoc, FieldEdit, FieldSpec, FieldType, FieldUiMeta, GuardSpec, SchemaDoc, SchemaError,
    SchemaHooks, SchemaMetadata, SlotSpec, TextEncoding, TextErrorPolicy, TransformSpec,
    Value as SchemaValue, VerificationReport, SCHEMA_VERSION_1,
};
use serde_json::Value as Json;
use sha1::Digest as _;
use std::collections::{BTreeMap, HashMap, HashSet};
pub use ws_save::owner_charmap;

/// Digest provider implementing SHA-1 and SHA-256 for `formatkit-schema`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WsDigestProvider;

impl DigestProvider for WsDigestProvider {
    fn digest(&self, algorithm: &str, data: &[u8]) -> Result<Vec<u8>> {
        match algorithm {
            "sha1" => Ok(sha1::Sha1::digest(data).to_vec()),
            "sha256" => Ok(sha2::Sha256::digest(data).to_vec()),
            other => Err(CoreError::Unsupported(format!(
                "digest algorithm `{other}`"
            ))),
        }
    }
}

type ValidatorFn<'a> =
    Box<dyn Fn(&DecodedDoc, Option<&DecodeContext>) -> std::result::Result<(), String> + 'a>;

/// Host extension hooks for WonderSwan save schemas.
pub struct WsSaveHooks<'a> {
    context: Option<&'a DecodeContext>,
    raw_bytes: Option<&'a [u8]>,
    digest: WsDigestProvider,
    charmaps: BTreeMap<String, Charmap>,
    validators: BTreeMap<String, ValidatorFn<'a>>,
}

impl Default for WsSaveHooks<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> WsSaveHooks<'a> {
    /// Create hooks with built-in SHA-1/SHA-256 digests, reversible transforms,
    /// and the console owner-name charmap.
    #[must_use]
    pub fn new() -> Self {
        Self {
            context: None,
            raw_bytes: None,
            digest: WsDigestProvider,
            charmaps: BTreeMap::new(),
            validators: BTreeMap::new(),
        }
    }

    /// Create hooks bound to an external [`DecodeContext`] (for lookup tables and
    /// companion images).
    #[must_use]
    pub fn with_context(context: &'a DecodeContext) -> Self {
        Self {
            context: Some(context),
            ..Self::new()
        }
    }

    /// Bind the exact raw save bytes for raw-byte validators such as `ws_non_blank`.
    #[must_use]
    pub fn with_raw_bytes(mut self, raw_bytes: &'a [u8]) -> Self {
        self.raw_bytes = Some(raw_bytes);
        self
    }

    /// Access the bound external [`DecodeContext`], if any.
    #[must_use]
    pub fn context(&self) -> Option<&'a DecodeContext> {
        self.context
    }

    /// Register a custom named [`Charmap`] for schema text fields.
    pub fn register_charmap(&mut self, name: impl Into<String>, charmap: Charmap) -> &mut Self {
        self.charmaps.insert(name.into(), charmap);
        self
    }

    /// Register a named host semantic validator receiving the decoded document
    /// and optional [`DecodeContext`].
    pub fn register_validator<F>(&mut self, name: impl Into<String>, validator: F) -> &mut Self
    where
        F: Fn(&DecodedDoc, Option<&DecodeContext>) -> std::result::Result<(), String> + 'a,
    {
        self.validators.insert(name.into(), Box::new(validator));
        self
    }
}

fn parse_u64_param(
    params: &BTreeMap<String, String>,
    key: &str,
) -> std::result::Result<u64, String> {
    let raw = params
        .get(key)
        .ok_or_else(|| format!("missing transform parameter `{key}`"))?;
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|_| format!("invalid hex parameter `{key}`: {raw}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|_| format!("invalid integer parameter `{key}`: {raw}"))
    }
}

fn parse_opt_usize_param(
    params: &BTreeMap<String, String>,
    key: &str,
) -> std::result::Result<Option<usize>, String> {
    match params.get(key) {
        None => Ok(None),
        Some(_) => {
            let v = parse_u64_param(params, key)?;
            usize::try_from(v)
                .map(Some)
                .map_err(|_| format!("parameter `{key}` overflows usize"))
        }
    }
}

fn apply_xor_rotate_feedback(
    bytes: &[u8],
    params: &BTreeMap<String, String>,
    direction: &str,
) -> std::result::Result<Vec<u8>, String> {
    let bits = u32::try_from(parse_u64_param(params, "bits")?)
        .map_err(|_| "invalid `bits` parameter".to_owned())?;
    let word_bytes = match bits {
        8 => 1usize,
        16 => 2usize,
        32 => 4usize,
        64 => 8usize,
        _ => {
            return Err(format!(
                "xor-rotate-feedback buffer transform requires bits in {{8,16,32,64}}, got {bits}"
            ));
        }
    };
    let feedback_bit = parse_u64_param(params, "feedback_bit")?;
    let xor_mask = parse_u64_param(params, "xor_mask")?;
    let max_rounds = match params.get("max_rounds") {
        Some(_) => parse_u64_param(params, "max_rounds")?,
        None => 65536,
    };
    let rounds_base = match params.get("rounds") {
        Some(_) => usize::try_from(parse_u64_param(params, "rounds")?)
            .map_err(|_| "rounds overflow".to_owned())?,
        None => match params.get("rounds_base") {
            Some(_) => usize::try_from(parse_u64_param(params, "rounds_base")?)
                .map_err(|_| "rounds_base overflow".to_owned())?,
            None => 1,
        },
    };
    let rounds_step = match params.get("rounds_step") {
        Some(_) => usize::try_from(parse_u64_param(params, "rounds_step")?)
            .map_err(|_| "rounds_step overflow".to_owned())?,
        None => 0,
    };
    let endian = match params.get("endian").map(String::as_str) {
        None | Some("little" | "le" | "LE") => Endian::Little,
        Some("big" | "be" | "BE") => Endian::Big,
        Some(other) => return Err(format!("invalid endian `{other}`")),
    };
    let offset = parse_opt_usize_param(params, "offset")?.unwrap_or(0);
    if offset > bytes.len() {
        return Err(format!(
            "transform offset {offset} exceeds buffer length {}",
            bytes.len()
        ));
    }
    let length = parse_opt_usize_param(params, "length")?.unwrap_or(bytes.len() - offset);
    let end = offset
        .checked_add(length)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| "transform range exceeds buffer length".to_owned())?;
    if !length.is_multiple_of(word_bytes) {
        return Err(format!(
            "transform length {length} is not aligned to {word_bytes}-byte words"
        ));
    }

    let word_params = serde_json::json!({
        "bits": bits,
        "feedback_bit": feedback_bit,
        "xor_mask": xor_mask,
        "max_rounds": max_rounds,
        "direction": direction,
    });
    let mut out = bytes.to_vec();
    for (idx, chunk) in out[offset..end].chunks_exact_mut(word_bytes).enumerate() {
        let rounds = rounds_base
            .checked_add(idx.saturating_mul(rounds_step))
            .ok_or_else(|| "rounds overflow".to_owned())?;
        let raw_word = match (word_bytes, endian) {
            (1, _) => u64::from(chunk[0]),
            (2, Endian::Little) => u64::from(u16::from_le_bytes([chunk[0], chunk[1]])),
            (2, Endian::Big) => u64::from(u16::from_be_bytes([chunk[0], chunk[1]])),
            (4, Endian::Little) => {
                u64::from(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            }
            (4, Endian::Big) => {
                u64::from(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            }
            (8, Endian::Little) => u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]),
            (8, Endian::Big) => u64::from_be_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]),
            _ => unreachable!(),
        };
        let transformed =
            crate::transform::word(raw_word, rounds, &word_params).map_err(|e| e.to_string())?;
        match (word_bytes, endian) {
            (1, _) => chunk[0] = transformed as u8,
            (2, Endian::Little) => chunk.copy_from_slice(&(transformed as u16).to_le_bytes()),
            (2, Endian::Big) => chunk.copy_from_slice(&(transformed as u16).to_be_bytes()),
            (4, Endian::Little) => chunk.copy_from_slice(&(transformed as u32).to_le_bytes()),
            (4, Endian::Big) => chunk.copy_from_slice(&(transformed as u32).to_be_bytes()),
            (8, Endian::Little) => chunk.copy_from_slice(&transformed.to_le_bytes()),
            (8, Endian::Big) => chunk.copy_from_slice(&transformed.to_be_bytes()),
            _ => unreachable!(),
        }
    }
    Ok(out)
}

fn parse_csv_usize(raw: &str) -> std::result::Result<Vec<usize>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    raw.split(',')
        .map(|part| {
            let trimmed = part.trim();
            trimmed
                .parse::<usize>()
                .map_err(|_| format!("invalid index `{trimmed}`"))
        })
        .collect()
}

fn parse_csv_u16(raw: &str) -> std::result::Result<Vec<u16>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    raw.split(',')
        .map(|part| {
            let trimmed = part.trim();
            let parsed = if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u16::from_str_radix(hex, 16)
            } else {
                trimmed.parse::<u16>()
            };
            parsed.map_err(|_| format!("invalid u16 mask `{trimmed}`"))
        })
        .collect()
}

fn apply_scramble_words(
    bytes: &[u8],
    params: &BTreeMap<String, String>,
    reverse: bool,
) -> std::result::Result<Vec<u8>, String> {
    let order = parse_csv_usize(
        params
            .get("order")
            .ok_or_else(|| "missing `order` parameter".to_owned())?,
    )?;
    let masks = parse_csv_u16(
        params
            .get("masks")
            .ok_or_else(|| "missing `masks` parameter".to_owned())?,
    )?;
    if order.len() != masks.len() {
        return Err("`order` and `masks` lengths must match".into());
    }
    let offset = parse_opt_usize_param(params, "offset")?.unwrap_or(0);
    let expected_len = order
        .len()
        .checked_mul(2)
        .ok_or_else(|| "scramble length overflow".to_owned())?;
    let length = parse_opt_usize_param(params, "length")?.unwrap_or(expected_len);
    if length != expected_len {
        return Err(format!(
            "scramble length {length} does not match order width {expected_len}"
        ));
    }
    let end = offset
        .checked_add(length)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| "scramble range exceeds buffer length".to_owned())?;

    let slice = &bytes[offset..end];
    let transformed = if !reverse {
        ws_save::checksum::scramble_words(slice, &order, &masks).map_err(|e| e.to_string())?
    } else {
        let mut inv_order = vec![0usize; order.len()];
        let mut inv_masks = vec![0u16; masks.len()];
        let mut seen = vec![false; order.len()];
        for (i, (&src_idx, &mask)) in order.iter().zip(&masks).enumerate() {
            let slot = seen
                .get_mut(src_idx)
                .ok_or_else(|| format!("scramble order index {src_idx} out of range"))?;
            if *slot {
                return Err(format!("duplicate scramble order index {src_idx}"));
            }
            *slot = true;
            inv_order[src_idx] = i;
            inv_masks[src_idx] = mask;
        }
        ws_save::checksum::scramble_words(slice, &inv_order, &inv_masks)
            .map_err(|e| e.to_string())?
    };

    let mut out = bytes.to_vec();
    out[offset..end].copy_from_slice(&transformed);
    Ok(out)
}

fn apply_linear_seed_stream(
    bytes: &[u8],
    params: &BTreeMap<String, String>,
    encode: bool,
) -> std::result::Result<Vec<u8>, String> {
    let offset = parse_opt_usize_param(params, "offset")?.unwrap_or(3);
    let seed_offset = parse_opt_usize_param(params, "seed_offset")?.unwrap_or(2);
    let base_add = u8::try_from(parse_opt_usize_param(params, "base_add")?.unwrap_or(76))
        .map_err(|_| "linear-seed-stream `base_add` overflows u8".to_owned())?;
    let step_mask = u8::try_from(parse_opt_usize_param(params, "step_mask")?.unwrap_or(127))
        .map_err(|_| "linear-seed-stream `step_mask` overflows u8".to_owned())?;
    let step_bias = u8::try_from(parse_opt_usize_param(params, "step_bias")?.unwrap_or(64))
        .map_err(|_| "linear-seed-stream `step_bias` overflows u8".to_owned())?;
    let index_base = parse_opt_usize_param(params, "index_base")?.unwrap_or(1);

    if seed_offset >= bytes.len() {
        return Err(format!(
            "linear-seed-stream seed_offset {seed_offset} exceeds buffer length {}",
            bytes.len()
        ));
    }
    if offset > bytes.len() {
        return Err(format!(
            "linear-seed-stream offset {offset} exceeds buffer length {}",
            bytes.len()
        ));
    }

    let seed = bytes[seed_offset];
    let step = (seed & step_mask).wrapping_add(step_bias);
    let mut out = bytes.to_vec();
    for (k, slot) in out[offset..].iter_mut().enumerate() {
        let delta =
            base_add.wrapping_add((index_base as u8).wrapping_add(k as u8).wrapping_mul(step));
        *slot = if encode {
            slot.wrapping_add(delta)
        } else {
            slot.wrapping_sub(delta)
        };
    }
    Ok(out)
}

fn verify_external_table_hash(
    name: &str,
    table_key: &str,
    doc: &DecodedDoc,
    context: Option<&DecodeContext>,
) -> std::result::Result<(), SchemaError> {
    let Some(table) = context
        .and_then(|ctx| ctx.tables.get(table_key))
        .filter(|t| !t.is_empty())
    else {
        return Err(SchemaError::HookFailed {
            kind: "validator",
            name: name.to_owned(),
            detail: format!("external semantic table required: {table_key}"),
        });
    };
    let obj = doc
        .value
        .as_object()
        .ok_or_else(|| SchemaError::HookFailed {
            kind: "validator",
            name: name.to_owned(),
            detail: "decoded document is not an object".into(),
        })?;
    let mut codes = Vec::with_capacity(44);
    for field_name in [
        "password_chars_0_9",
        "password_chars_10_19",
        "password_chars_20_29",
        "password_chars_30_39",
        "password_chars_40_43",
    ] {
        let Some(SchemaValue::Bytes(chunk)) = obj.get(field_name) else {
            return Err(SchemaError::HookFailed {
                kind: "validator",
                name: name.to_owned(),
                detail: format!("missing byte field `{field_name}` for external table hash"),
            });
        };
        codes.extend_from_slice(chunk);
    }
    if codes.len() != 44 {
        return Err(SchemaError::HookFailed {
            kind: "validator",
            name: name.to_owned(),
            detail: format!("expected 44 code bytes, got {}", codes.len()),
        });
    }
    let mut bx = 0usize;
    let mut h = 0u8;
    for &code in &codes[..42] {
        let Some(&entry) = table.get(bx) else {
            return Err(SchemaError::HookFailed {
                kind: "validator",
                name: name.to_owned(),
                detail: format!("external lookup table `{table_key}` out of bounds at {bx}"),
            });
        };
        bx = usize::from(entry) + usize::from(code);
        h = h.wrapping_add(bx as u8);
    }
    if (codes[42] & 3) != (h >> 6) || codes[43] != (h & 63) {
        return Err(SchemaError::HookFailed {
            kind: "validator",
            name: name.to_owned(),
            detail: format!("external table `{table_key}` hash mismatch"),
        });
    }
    Ok(())
}

fn param_u64(params: Option<&SchemaValue>, key: &str) -> std::result::Result<Option<u64>, String> {
    let Some(obj) = params.and_then(SchemaValue::as_object) else {
        return Ok(None);
    };
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    if let Some(u) = val.as_u64() {
        return Ok(Some(u));
    }
    if let Some(i) = val.as_i64().filter(|&i| i >= 0) {
        return Ok(Some(i as u64));
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        let parsed = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
        } else {
            trimmed.parse::<u64>()
        };
        return parsed
            .map(Some)
            .map_err(|_| format!("invalid integer parameter `{key}`: {s}"));
    }
    Err(format!(
        "checksum parameter `{key}` must be an unsigned integer"
    ))
}

fn param_str<'a>(params: Option<&'a SchemaValue>, key: &str) -> Option<&'a str> {
    params
        .and_then(SchemaValue::as_object)
        .and_then(|obj| obj.get(key))
        .and_then(SchemaValue::as_str)
}

fn param_bool(params: Option<&SchemaValue>, key: &str) -> bool {
    params
        .and_then(SchemaValue::as_object)
        .and_then(|obj| obj.get(key))
        .and_then(|v| match v {
            SchemaValue::Bool(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false)
}

fn compute_ws_fold_hook(
    name: &str,
    params: Option<&SchemaValue>,
    data: &[u8],
) -> std::result::Result<u64, String> {
    let unit = match param_str(params, "unit").unwrap_or("byte") {
        "byte" => ws_save::checksum::Unit::Byte,
        "word-le" | "word_le" => ws_save::checksum::Unit::Word(Endian::Little),
        "word-be" | "word_be" => ws_save::checksum::Unit::Word(Endian::Big),
        other => return Err(format!("invalid fold unit `{other}`")),
    };
    let default_fold = match name {
        "ws_weighted_offset" | "weighted_offset" => "weighted_offset",
        "ws_rotate_then_sum" | "rotate_then_sum" => "rotate_then_sum",
        "ws_sum_then_rotate" | "sum_then_rotate" => "sum_then_rotate",
        _ => "sum",
    };
    let rotate_shift = || -> std::result::Result<u32, String> {
        let raw = param_u64(params, "rotate")?
            .or(param_u64(params, "shift")?)
            .unwrap_or(1);
        u32::try_from(raw).map_err(|_| "rotate shift overflows u32".to_owned())
    };
    let fold = match param_str(params, "fold").unwrap_or(default_fold) {
        "sum" => ws_save::checksum::Fold::Sum,
        "xor" => ws_save::checksum::Fold::Xor,
        "rotate_then_sum" | "rotate-then-sum" => {
            ws_save::checksum::Fold::RotateThenSum(rotate_shift()?)
        }
        "sum_then_rotate" | "sum-then-rotate" => {
            ws_save::checksum::Fold::SumThenRotate(rotate_shift()?)
        }
        "weighted_offset" | "weighted-offset" => ws_save::checksum::Fold::WeightedOffset,
        other => return Err(format!("invalid fold op `{other}`")),
    };
    let default_bits = match unit {
        ws_save::checksum::Unit::Byte => 16u64,
        ws_save::checksum::Unit::Word(_) => 16u64,
    };
    let bits = u32::try_from(param_u64(params, "bits")?.unwrap_or(default_bits))
        .map_err(|_| "bits overflows u32".to_owned())?;
    let seed = param_u64(params, "seed")?.unwrap_or(0);
    let xor_out = param_u64(params, "xor_out")?.unwrap_or(0);
    let offset_base = param_u64(params, "offset_base")?.unwrap_or(0);
    let rule = ws_save::checksum::Rule {
        unit,
        fold,
        bits,
        seed,
        xor_out,
        offset_base,
    };
    // A shared flags word can contain bits outside the protected record.
    let mut masked;
    let data = if let Some(mask) = param_u64(params, "first_word_mask")? {
        let mask = u16::try_from(mask).map_err(|_| "first_word_mask overflows u16")?;
        if !matches!(unit, ws_save::checksum::Unit::Word(Endian::Little)) {
            return Err("first_word_mask requires word-le".into());
        }
        masked = data.to_vec();
        let first = masked.first_chunk_mut::<2>().ok_or("missing flags word")?;
        *first = (u16::from_le_bytes(*first) & mask).to_le_bytes();
        masked.as_slice()
    } else {
        data
    };
    let mut val = rule.compute(data).map_err(|e| e.to_string())?;
    if param_bool(params, "negate") {
        val = ws_save::checksum::negate(val, bits).map_err(|e| e.to_string())?;
    }
    Ok(val)
}

fn compute_ws_crc16_hook(
    params: Option<&SchemaValue>,
    data: &[u8],
) -> std::result::Result<u64, String> {
    let base = match param_str(params, "preset") {
        Some("x25") => ws_save::checksum::Crc16::X25,
        _ => ws_save::checksum::Crc16::KERMIT,
    };
    let polynomial = match param_u64(params, "polynomial")? {
        Some(v) => u16::try_from(v).map_err(|_| "crc16 polynomial overflows u16".to_owned())?,
        None => base.polynomial,
    };
    let seed = match param_u64(params, "seed")? {
        Some(v) => u16::try_from(v).map_err(|_| "crc16 seed overflows u16".to_owned())?,
        None => base.seed,
    };
    let xor_out = match param_u64(params, "xor_out")? {
        Some(v) => u16::try_from(v).map_err(|_| "crc16 xor_out overflows u16".to_owned())?,
        None => base.xor_out,
    };
    let swap_bytes = if params
        .and_then(SchemaValue::as_object)
        .is_some_and(|o| o.contains_key("swap_bytes"))
    {
        param_bool(params, "swap_bytes")
    } else {
        base.swap_bytes
    };
    let crc = ws_save::checksum::Crc16 {
        polynomial,
        seed,
        xor_out,
        swap_bytes,
    };
    Ok(u64::from(crc.compute(data)))
}

impl SchemaHooks for WsSaveHooks<'_> {
    fn digest_provider(&self) -> Option<&dyn DigestProvider> {
        Some(&self.digest)
    }

    fn checksum(
        &self,
        name: &str,
        params: Option<&SchemaValue>,
        data: &[u8],
    ) -> std::result::Result<u64, SchemaError> {
        match name {
            "ws_xor_sum8" | "xor_sum8" => Ok(u64::from(ws_save::checksum::xor_sum8(data))),
            "ws_lane_sum_xor" | "lane_sum_xor" => ws_save::checksum::lane_sum_xor(data)
                .map(u64::from)
                .map_err(|e| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: e.to_string(),
                }),
            "ws_rolling_pair" | "rolling_pair" => {
                Ok(u64::from(ws_save::checksum::rolling_pair(data)))
            }
            "ws_rotate_sum_right" | "rotate_sum_right" => ws_save::checksum::rotate_sum_right(data)
                .map(u64::from)
                .map_err(|e| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: e.to_string(),
                }),
            "ws_fold" | "fold" | "ws_weighted_offset" | "weighted_offset"
            | "ws_rotate_then_sum" | "rotate_then_sum" | "ws_sum_then_rotate"
            | "sum_then_rotate" => {
                compute_ws_fold_hook(name, params, data).map_err(|detail| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail,
                })
            }
            "ws_crc16" | "crc16" => {
                compute_ws_crc16_hook(params, data).map_err(|detail| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail,
                })
            }
            "ws_sub8" | "sub8" => {
                let seed = param_u64(params, "seed")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0);
                let mut acc = seed as u8;
                for &b in data {
                    acc = acc.wrapping_sub(b);
                }
                Ok(u64::from(acc))
            }
            "ws_strided_sum16" => {
                let stride = usize::try_from(
                    param_u64(params, "stride")
                        .map_err(|detail| SchemaError::HookFailed {
                            kind: "checksum",
                            name: name.to_owned(),
                            detail,
                        })?
                        .unwrap_or(4),
                )
                .map_err(|_| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: "stride overflows usize".into(),
                })?;
                let take = usize::try_from(
                    param_u64(params, "take")
                        .map_err(|detail| SchemaError::HookFailed {
                            kind: "checksum",
                            name: name.to_owned(),
                            detail,
                        })?
                        .unwrap_or(2),
                )
                .map_err(|_| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: "take overflows usize".into(),
                })?;
                if stride == 0 {
                    return Err(SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail: "stride must be nonzero".into(),
                    });
                }
                let mut total = param_u64(params, "seed")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0) as u16;
                for chunk in data.chunks(stride) {
                    for &b in &chunk[..take.min(chunk.len())] {
                        total = total.wrapping_add(u16::from(b));
                    }
                }
                Ok(u64::from(total))
            }
            "ws_shift_sum_pair16" => {
                let mut a = 0u8;
                let mut b = 0u8;
                for &byte in data {
                    b = b.wrapping_mul(2);
                    a = a.wrapping_add(byte);
                    b = b.wrapping_add(a);
                }
                Ok(u64::from(a) | (u64::from(b) << 8))
            }
            "ws_inv_sum8_ramp4" => {
                let mut al = 0u8;
                for &b in data {
                    al = al.wrapping_add(b ^ 0xFF);
                }
                let val = u32::from_le_bytes([
                    al,
                    al.wrapping_add(1),
                    al.wrapping_add(2),
                    al.wrapping_add(3),
                ]);
                Ok(u64::from(val))
            }
            "ws_xor_index_sum8" => {
                let mut acc = 0u8;
                for (i, &b) in data.iter().enumerate() {
                    acc = acc.wrapping_add(b ^ (i as u8));
                }
                Ok(u64::from(acc))
            }
            "ws_sum_u16_ror_self" => {
                let mut s = 0u16;
                for chunk in data.chunks_exact(2) {
                    s = s.wrapping_add(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                let r = u32::from((s & 0xFF) % 16);
                if r != 0 {
                    s = s.rotate_right(r);
                }
                Ok(u64::from(s))
            }
            "ws_sum_u16_u32_not_hi_lo" => {
                let mut s = 0u32;
                for chunk in data.chunks_exact(2) {
                    s = s.wrapping_add(u32::from(u16::from_le_bytes([chunk[0], chunk[1]])));
                }
                let hi = (!(s >> 16)) as u16;
                let lo = (!s) as u16;
                Ok(u64::from(hi) | (u64::from(lo) << 16))
            }
            "ws_crc16_msb_shift_inv" => {
                let polynomial = param_u64(params, "polynomial")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0x1021) as u16;
                let seed = param_u64(params, "seed")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0xFFFF) as u16;
                Ok(u64::from(ws_crc16_msb_shift_inv(polynomial, seed, data)))
            }
            "ws_sum_u16_plus_last_byte" => {
                let seed = param_u64(params, "seed")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0) as u16;
                let extra_from_end = param_bool(params, "extra_trailing_byte");
                let (word_slice, extra) = if extra_from_end {
                    let Some((&last, rest)) = data.split_last() else {
                        return Ok(u64::from(seed));
                    };
                    (rest, last)
                } else {
                    let last = data.last().copied().unwrap_or(0);
                    (data, last)
                };
                let mut s = seed;
                for chunk in word_slice.chunks_exact(2) {
                    s = s.wrapping_add(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                let lo = ((s & 0xFF) as u8).wrapping_add(extra);
                Ok(u64::from((s & 0xFF00) | u16::from(lo)))
            }
            "ws_sum_u16_cond_tail" => {
                let body_bytes = usize::try_from(
                    param_u64(params, "body_bytes")
                        .map_err(|detail| SchemaError::HookFailed {
                            kind: "checksum",
                            name: name.to_owned(),
                            detail,
                        })?
                        .unwrap_or(data.len() as u64),
                )
                .map_err(|_| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: "body_bytes overflows usize".into(),
                })?;
                let flag_offset = usize::try_from(
                    param_u64(params, "flag_offset")
                        .map_err(|detail| SchemaError::HookFailed {
                            kind: "checksum",
                            name: name.to_owned(),
                            detail,
                        })?
                        .unwrap_or(0),
                )
                .map_err(|_| SchemaError::HookFailed {
                    kind: "checksum",
                    name: name.to_owned(),
                    detail: "flag_offset overflows usize".into(),
                })?;
                let flag_mask = param_u64(params, "flag_mask")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0) as u16;
                let split = body_bytes.min(data.len());
                let mut total = 0u16;
                for chunk in data[..split].chunks_exact(2) {
                    total = total.wrapping_add(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                if flag_offset.checked_add(2).is_some_and(|e| e <= split) {
                    let flag = u16::from_le_bytes([data[flag_offset], data[flag_offset + 1]]);
                    if (flag & flag_mask) != 0 {
                        for chunk in data[split..].chunks_exact(2) {
                            total = total.wrapping_add(u16::from_le_bytes([chunk[0], chunk[1]]));
                        }
                    }
                }
                Ok(u64::from(total))
            }
            "ws_sum_u16_tag16_u48" => {
                let tag = param_u64(params, "tag")
                    .map_err(|detail| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail,
                    })?
                    .unwrap_or(0) as u16;
                let mut total = 0u64;
                for chunk in data.chunks_exact(2) {
                    total = total.wrapping_add(u64::from(u16::from_le_bytes([chunk[0], chunk[1]])));
                }
                Ok(u64::from(tag) | ((total & 0xFFFF_FFFF_FFFF) << 16))
            }
            _ => Err(SchemaError::HookMissing {
                kind: "checksum",
                name: name.to_owned(),
            }),
        }
    }

    fn transform_forward(
        &self,
        name: &str,
        bytes: &[u8],
        params: &BTreeMap<String, String>,
    ) -> std::result::Result<Vec<u8>, SchemaError> {
        match name {
            "ws_xor_rotate_feedback" | "xor-rotate-feedback" => {
                apply_xor_rotate_feedback(bytes, params, "decode").map_err(|detail| {
                    SchemaError::HookFailed {
                        kind: "transform",
                        name: name.to_owned(),
                        detail,
                    }
                })
            }
            "ws_scramble_words" | "scramble_words" => apply_scramble_words(bytes, params, false)
                .map_err(|detail| SchemaError::HookFailed {
                    kind: "transform",
                    name: name.to_owned(),
                    detail,
                }),
            "ws_linear_seed_stream" | "linear-seed-stream" => {
                apply_linear_seed_stream(bytes, params, false).map_err(|detail| {
                    SchemaError::HookFailed {
                        kind: "transform",
                        name: name.to_owned(),
                        detail,
                    }
                })
            }
            _ => Err(SchemaError::HookMissing {
                kind: "transform",
                name: name.to_owned(),
            }),
        }
    }

    fn transform_reverse(
        &self,
        name: &str,
        bytes: &[u8],
        params: &BTreeMap<String, String>,
    ) -> std::result::Result<Vec<u8>, SchemaError> {
        match name {
            "ws_xor_rotate_feedback" | "xor-rotate-feedback" => {
                apply_xor_rotate_feedback(bytes, params, "encode").map_err(|detail| {
                    SchemaError::HookFailed {
                        kind: "transform",
                        name: name.to_owned(),
                        detail,
                    }
                })
            }
            "ws_scramble_words" | "scramble_words" => apply_scramble_words(bytes, params, true)
                .map_err(|detail| SchemaError::HookFailed {
                    kind: "transform",
                    name: name.to_owned(),
                    detail,
                }),
            "ws_linear_seed_stream" | "linear-seed-stream" => {
                apply_linear_seed_stream(bytes, params, true).map_err(|detail| {
                    SchemaError::HookFailed {
                        kind: "transform",
                        name: name.to_owned(),
                        detail,
                    }
                })
            }
            _ => Err(SchemaError::HookMissing {
                kind: "transform",
                name: name.to_owned(),
            }),
        }
    }

    fn validate(&self, name: &str, doc: &DecodedDoc) -> std::result::Result<(), SchemaError> {
        if let Some(validator) = self.validators.get(name) {
            return validator(doc, self.context).map_err(|detail| SchemaError::HookFailed {
                kind: "validator",
                name: name.to_owned(),
                detail,
            });
        }
        if let Some(table_key) = name
            .strip_prefix("ws_external_table_hash:")
            .or_else(|| name.strip_prefix("external_table_hash:"))
        {
            return verify_external_table_hash(name, table_key, doc, self.context);
        }
        if let Some(table_key) = name
            .strip_prefix("ws_require_table:")
            .or_else(|| name.strip_prefix("require_table:"))
        {
            let ctx = self.context.ok_or_else(|| SchemaError::HookFailed {
                kind: "validator",
                name: name.to_owned(),
                detail: format!("external decode context required for table `{table_key}`"),
            })?;
            return match ctx.tables.get(table_key) {
                Some(bytes) if !bytes.is_empty() => Ok(()),
                _ => Err(SchemaError::HookFailed {
                    kind: "validator",
                    name: name.to_owned(),
                    detail: format!("external lookup table `{table_key}` missing or empty"),
                }),
            };
        }
        if name == "ws_puzzle_progress_1911" {
            let valid = self.raw_bytes.is_some_and(|raw| {
                if raw.len() != 2048 {
                    return false;
                }
                // Boot at 5000:0000 compares signed little-endian words.
                let word = |i: usize| i16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]);
                word(0) == 0x1911 && word(7) <= 80 && word(0x12) <= 18 && word(0x1f) <= 18
            });
            return valid.then_some(()).ok_or_else(|| SchemaError::HookFailed {
                kind: "validator",
                name: name.to_owned(),
                detail: "cartridge save failed loader checks".into(),
            });
        }
        if name == "ws_non_blank" || name == "ws_any_checksum_active" {
            let (has_non_zero, has_non_ff) = if let Some(raw) = self.raw_bytes {
                (
                    raw.iter().any(|&b| b != 0x00),
                    raw.iter().any(|&b| b != 0xFF),
                )
            } else {
                let mut nz = false;
                let mut nff = false;
                fn scan_val(v: &SchemaValue, nz: &mut bool, nff: &mut bool) {
                    match v {
                        SchemaValue::UInt(u) => {
                            if *u != 0 {
                                *nz = true;
                            }
                            if !matches!(*u, 0xFF | 0xFFFF | 0xFF_FFFF | 0xFFFF_FFFF | u64::MAX) {
                                *nff = true;
                            }
                        }
                        SchemaValue::Int(i) => {
                            if *i != 0 {
                                *nz = true;
                            }
                            if *i != -1 {
                                *nff = true;
                            }
                        }
                        SchemaValue::Bytes(bs) => {
                            for &b in bs {
                                if b != 0 {
                                    *nz = true;
                                }
                                if b != 0xFF {
                                    *nff = true;
                                }
                            }
                        }
                        SchemaValue::String(s) => {
                            if s.chars().any(|c| c != '\0') {
                                *nz = true;
                            }
                            if s.chars().any(|c| c != '\0' && c != '\u{FFFD}') {
                                *nff = true;
                            }
                        }
                        SchemaValue::Array(arr) => {
                            for item in arr {
                                scan_val(item, nz, nff);
                            }
                        }
                        SchemaValue::Object(map) => {
                            for item in map.values() {
                                scan_val(item, nz, nff);
                            }
                        }
                        _ => {}
                    }
                }
                scan_val(&doc.value, &mut nz, &mut nff);
                for gap in &doc.unclaimed_gaps {
                    for &b in &gap.bytes {
                        if b != 0 {
                            nz = true;
                        }
                        if b != 0xFF {
                            nff = true;
                        }
                    }
                }
                (nz, nff)
            };
            if !has_non_zero {
                return Err(SchemaError::HookFailed {
                    kind: "validator",
                    name: name.to_owned(),
                    detail: "blank all-0x00 save image rejected".into(),
                });
            }
            if !has_non_ff {
                return Err(SchemaError::HookFailed {
                    kind: "validator",
                    name: name.to_owned(),
                    detail: "blank all-0xFF save image rejected".into(),
                });
            }
            if name == "ws_any_checksum_active" && doc.checksum_results.is_empty() {
                return Err(SchemaError::HookFailed {
                    kind: "validator",
                    name: name.to_owned(),
                    detail: "no active checksummed save slot found".into(),
                });
            }
            return Ok(());
        }
        if name == "ws_context_tables" {
            return if self.context.is_some() {
                Ok(())
            } else {
                Err(SchemaError::HookFailed {
                    kind: "validator",
                    name: name.to_owned(),
                    detail: "external decode context required".into(),
                })
            };
        }
        Err(SchemaError::HookMissing {
            kind: "validator",
            name: name.to_owned(),
        })
    }

    fn charmap(&self, name: &str) -> Option<&Charmap> {
        if let Some(custom) = self.charmaps.get(name) {
            return Some(custom);
        }
        match name {
            "ws_owner" | "ws-owner" => Some(owner_charmap()),
            _ => None,
        }
    }
}

/// Translated checksum algorithm binding from a `ws-saves` definition's
/// `checksums` table (`fold` or `crc16`).
#[derive(Debug, Clone, PartialEq)]
pub struct TranslatedChecksumBinding {
    pub name: String,
    pub algorithm: ChecksumAlgorithm,
    pub stored_width: usize,
    pub endian: Endian,
    pub seed: Option<u64>,
    pub xor_out: Option<u64>,
}

/// Translate one declarative checksum binding from `definition["checksums"]`
/// into a `formatkit-schema` [`ChecksumAlgorithm`] descriptor (native for standard
/// fold/CRC16 algorithms, or [`ChecksumAlgorithm::Hook`] for bespoke `ws-save::checksum`
/// algorithms).
pub fn translate_checksum_binding(name: &str, binding: &Json) -> Result<TranslatedChecksumBinding> {
    let algorithm_name = binding["algorithm"]
        .as_str()
        .ok_or_else(|| bad(format!("checksum binding `{name}` missing algorithm")))?;
    let params = &binding["parameters"];
    match algorithm_name {
        "fold" => {
            let unit = params["unit"]
                .as_str()
                .ok_or_else(|| bad(format!("fold checksum `{name}` missing unit")))?;
            let fold = params["fold"]
                .as_str()
                .ok_or_else(|| bad(format!("fold checksum `{name}` missing fold")))?;
            let bits = params["bits"]
                .as_u64()
                .ok_or_else(|| bad(format!("fold checksum `{name}` missing bits")))?;
            let seed = params["seed"].as_u64().unwrap_or(0);
            let xor_out = params["xor_out"].as_u64().unwrap_or(0);
            let offset_base = params["offset_base"].as_u64().unwrap_or(0);
            let negate = params["negate"].as_bool().unwrap_or(false);
            let rotate = params["rotate"]
                .as_u64()
                .or_else(|| params["shift"].as_u64());

            if offset_base == 0 && !negate {
                if let Some((algorithm, stored_width)) = match (unit, fold, bits) {
                    ("byte", "sum", 8) => Some((ChecksumAlgorithm::Sum8, 1)),
                    ("byte", "sum", 16) => Some((ChecksumAlgorithm::Sum16, 2)),
                    ("byte", "sum", 32) => Some((ChecksumAlgorithm::Sum32, 4)),
                    ("byte", "xor", 8) => Some((ChecksumAlgorithm::Xor8, 1)),
                    ("word-le", "sum", 16) => Some((ChecksumAlgorithm::SumU16Words, 2)),
                    ("word-le", "sum", 32) => Some((ChecksumAlgorithm::SumU32Words, 4)),
                    ("word-le", "xor", 16) => Some((ChecksumAlgorithm::Xor16, 2)),
                    ("word-le", "xor", 32) => Some((ChecksumAlgorithm::Xor32, 4)),
                    _ => None,
                } {
                    return Ok(TranslatedChecksumBinding {
                        name: name.to_owned(),
                        algorithm,
                        stored_width,
                        endian: Endian::Little,
                        seed: (seed != 0).then_some(seed),
                        xor_out: (xor_out != 0).then_some(xor_out),
                    });
                }
            }

            let stored_width = match bits {
                1..=8 => 1,
                9..=16 => 2,
                17..=32 => 4,
                33..=64 => 8,
                _ => {
                    return Err(bad(format!(
                        "unsupported fold checksum `{name}` width ({bits})"
                    )));
                }
            };
            let mut hook_params = BTreeMap::new();
            hook_params.insert("unit".into(), SchemaValue::String(unit.to_owned()));
            hook_params.insert("fold".into(), SchemaValue::String(fold.to_owned()));
            hook_params.insert("bits".into(), SchemaValue::UInt(bits));
            if seed != 0 {
                hook_params.insert("seed".into(), SchemaValue::UInt(seed));
            }
            if xor_out != 0 {
                hook_params.insert("xor_out".into(), SchemaValue::UInt(xor_out));
            }
            if offset_base != 0 {
                hook_params.insert("offset_base".into(), SchemaValue::UInt(offset_base));
            }
            if let Some(r) = rotate {
                hook_params.insert("rotate".into(), SchemaValue::UInt(r));
            }
            if negate {
                hook_params.insert("negate".into(), SchemaValue::Bool(true));
            }
            let endian = if unit == "word-be" {
                Endian::Big
            } else {
                Endian::Little
            };
            Ok(TranslatedChecksumBinding {
                name: name.to_owned(),
                algorithm: ChecksumAlgorithm::Hook {
                    name: "ws_fold".into(),
                    params: Some(SchemaValue::Object(hook_params)),
                },
                stored_width,
                endian,
                seed: None,
                xor_out: None,
            })
        }
        "crc16" => {
            let polynomial = params["polynomial"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| bad(format!("crc16 checksum `{name}` missing polynomial")))?;
            let seed = params["seed"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| bad(format!("crc16 checksum `{name}` missing seed")))?;
            let xor_out = params["xor_out"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| bad(format!("crc16 checksum `{name}` missing xor_out")))?;
            let swap_bytes = params["swap_bytes"]
                .as_bool()
                .ok_or_else(|| bad(format!("crc16 checksum `{name}` missing swap_bytes")))?;
            let (algorithm, spec_seed, spec_xor_out) = match (polynomial, seed, xor_out, swap_bytes)
            {
                (0x8408, 0x0000, 0x0000, false) => (ChecksumAlgorithm::Crc16Kermit, None, None),
                (0x8408, 0xffff, 0xffff, false) => (ChecksumAlgorithm::Crc16X25, None, None),
                _ => (
                    ChecksumAlgorithm::Crc16Custom {
                        polynomial,
                        reflected: true,
                        swap_bytes,
                    },
                    Some(u64::from(seed)),
                    Some(u64::from(xor_out)),
                ),
            };
            Ok(TranslatedChecksumBinding {
                name: name.to_owned(),
                algorithm,
                stored_width: 2,
                endian: Endian::Little,
                seed: spec_seed,
                xor_out: spec_xor_out,
            })
        }
        "xor_sum8" | "lane_sum_xor" | "rolling_pair" | "rotate_sum_right" => {
            Ok(TranslatedChecksumBinding {
                name: name.to_owned(),
                algorithm: ChecksumAlgorithm::Hook {
                    name: format!("ws_{algorithm_name}"),
                    params: None,
                },
                stored_width: 2,
                endian: Endian::Little,
                seed: None,
                xor_out: None,
            })
        }
        other => Err(bad(format!(
            "unsupported checksum binding `{name}` algorithm `{other}`"
        ))),
    }
}

/// Build a concrete [`ChecksumSpec`] from a `ws-saves` checksum binding and explicit
/// covered ranges + storage offset.
pub fn checksum_spec_from_binding(
    name: &str,
    binding: &Json,
    covered_ranges: Vec<ByteRange>,
    stored_offset: usize,
    zero_stored_field: bool,
) -> Result<ChecksumSpec> {
    checksum_spec_from_binding_conditional(
        name,
        binding,
        covered_ranges,
        stored_offset,
        zero_stored_field,
        None,
    )
}

/// Build a concrete [`ChecksumSpec`] with an optional [`GuardSpec`] condition so
/// inactive/empty multi-slot saves are skipped during verification and re-signing.
pub fn checksum_spec_from_binding_conditional(
    name: &str,
    binding: &Json,
    covered_ranges: Vec<ByteRange>,
    stored_offset: usize,
    zero_stored_field: bool,
    condition: Option<GuardSpec>,
) -> Result<ChecksumSpec> {
    let translated = translate_checksum_binding(name, binding)?;
    Ok(ChecksumSpec {
        name: translated.name,
        algorithm: translated.algorithm,
        covered_ranges,
        stored_offset,
        stored_width: translated.stored_width,
        endian: Some(translated.endian),
        zero_stored_field,
        seed: translated.seed,
        xor_out: translated.xor_out,
        condition,
    })
}

fn sanitize_schema_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '.' | '[' | ']' => out.push('_'),
            _ => out.push(ch),
        }
    }
    if out.is_empty() {
        out.push_str("field");
    }
    out
}

pub(crate) fn canonical_field_names(fields: &[Field]) -> Vec<String> {
    let sanitized: Vec<String> = fields
        .iter()
        .map(|f| sanitize_schema_ident(&f.name))
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(sanitized.len());
    for name in &sanitized {
        *counts.entry(name.as_str()).or_insert(0) += 1;
    }
    sanitized
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            if counts[name.as_str()] > 1 {
                format!("{name}#{idx}")
            } else {
                name.clone()
            }
        })
        .collect()
}

/// Return the canonical [`FieldSpec`] name for field index `field` in [`def_to_schema_doc`].
pub fn schema_field_name(format: &Format, field: usize) -> Result<String> {
    if field >= format.fields.len() {
        return Err(bad("unknown field index"));
    }
    let names = canonical_field_names(&format.fields);
    Ok(names[field].clone())
}

/// Migration tier classification for bundled `ws-saves` definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationTier {
    /// Tier 1: declarative fields with explicit `ws-save` checksum bindings.
    Tier1ChecksumBound,
    /// Tier 2: declarative fields with mirrored `copy_groups`.
    Tier2CopyGroup,
    /// Tier 3: declarative fields with CJK text (`ShiftJis`, `Cp932`, or `EucJp`).
    Tier3CjkText,
    /// Tier 4: declarative fields with inline AST checksums or semantics.
    Tier4DeclarativeInline,
    /// Tier 5: program-only definition (0 declared fields, non-Freya).
    Tier5ProgramOnly,
    /// Tier 6: declarative fields with invertible bit-feedback word cipher.
    Tier6BitFeedbackCipher,
    /// Tier 7: declarative fields requiring external lookup tables (`DecodeContext::tables`).
    Tier7ExternalTable,
    /// Tier 8: 4-bank 256 KiB SRAM SoftFS carrier with inner payload schema.
    Tier8FreyaCarrier,
}

impl MigrationTier {
    /// Return `true` when this tier executes through `formatkit-schema` (all 8 tiers).
    #[must_use]
    pub const fn is_schema_migrated(self) -> bool {
        true
    }

    /// Return `true` for Phase 2 migrated tiers (`Tier1ChecksumBound`, `Tier2CopyGroup`, `Tier3CjkText`).
    #[must_use]
    pub const fn is_phase2_migrated(self) -> bool {
        matches!(
            self,
            Self::Tier1ChecksumBound | Self::Tier2CopyGroup | Self::Tier3CjkText
        )
    }
}

/// Extracted Freya SoftFS carrier metadata for a Tier 8 save definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreyaCarrierSpec {
    pub filename: String,
    pub expected_len: Option<usize>,
    pub has_linear_seed_stream: bool,
}

fn ast_find_call_str_arg(val: &Json, func_name: &str, arg_idx: usize) -> Option<String> {
    match val {
        Json::Object(map) => {
            if map.get("t").and_then(Json::as_str) == Some("Call")
                && map
                    .get("func")
                    .and_then(|f| f.get("id"))
                    .and_then(Json::as_str)
                    == Some(func_name)
            {
                if let Some(s) = map
                    .get("args")
                    .and_then(Json::as_array)
                    .and_then(|args| args.get(arg_idx))
                    .and_then(|a| a.get("value"))
                    .and_then(Json::as_str)
                {
                    return Some(s.to_owned());
                }
            }
            map.values()
                .find_map(|v| ast_find_call_str_arg(v, func_name, arg_idx))
        }
        Json::Array(items) => items
            .iter()
            .find_map(|v| ast_find_call_str_arg(v, func_name, arg_idx)),
        _ => None,
    }
}

fn ast_collect_call_str_args(val: &Json, func_name: &str, arg_idx: usize, out: &mut Vec<String>) {
    match val {
        Json::Object(map) => {
            if map.get("t").and_then(Json::as_str) == Some("Call")
                && map
                    .get("func")
                    .and_then(|f| f.get("id"))
                    .and_then(Json::as_str)
                    == Some(func_name)
            {
                if let Some(s) = map
                    .get("args")
                    .and_then(Json::as_array)
                    .and_then(|args| args.get(arg_idx))
                    .and_then(|a| a.get("value"))
                    .and_then(Json::as_str)
                {
                    if !out.iter().any(|existing| existing == s) {
                        out.push(s.to_owned());
                    }
                }
            }
            for v in map.values() {
                ast_collect_call_str_args(v, func_name, arg_idx, out);
            }
        }
        Json::Array(items) => {
            for v in items {
                ast_collect_call_str_args(v, func_name, arg_idx, out);
            }
        }
        _ => {}
    }
}

fn ast_find_len_compare(val: &Json, var_name: &str) -> Option<usize> {
    match val {
        Json::Object(map) => {
            if map.get("t").and_then(Json::as_str) == Some("Compare") {
                let left = &map["left"];
                if left["t"].as_str() == Some("Call")
                    && left["func"]["id"].as_str() == Some("len")
                    && left["args"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|a| a["id"].as_str())
                        == Some(var_name)
                {
                    if let Some(n) = map
                        .get("comparators")
                        .and_then(Json::as_array)
                        .and_then(|c| c.first())
                        .and_then(|c| c["value"].as_u64())
                        .and_then(|n| usize::try_from(n).ok())
                    {
                        return Some(n);
                    }
                }
            }
            map.values().find_map(|v| ast_find_len_compare(v, var_name))
        }
        Json::Array(items) => items.iter().find_map(|v| ast_find_len_compare(v, var_name)),
        _ => None,
    }
}

fn ast_contains_name(val: &Json, ident: &str) -> bool {
    match val {
        Json::Object(map) => {
            if map.get("t").and_then(Json::as_str) == Some("Name")
                && map.get("id").and_then(Json::as_str) == Some(ident)
            {
                return true;
            }
            map.values().any(|v| ast_contains_name(v, ident))
        }
        Json::Array(items) => items.iter().any(|v| ast_contains_name(v, ident)),
        _ => false,
    }
}

fn ast_contains_str_ci(val: &Json, needle: &str) -> bool {
    match val {
        Json::String(s) => s.to_ascii_lowercase().contains(needle),
        Json::Array(items) => items.iter().any(|v| ast_contains_str_ci(v, needle)),
        Json::Object(map) => map.values().any(|v| ast_contains_str_ci(v, needle)),
        _ => false,
    }
}

/// Detect whether `format` uses a 4-bank 256 KiB Freya SoftFS carrier and extract its filename.
#[must_use]
pub fn detect_freya_carrier(format: &Format) -> Option<FreyaCarrierSpec> {
    let program = &format.definition()["program"];
    let filename = ast_find_call_str_arg(program, "freya_softfs_file", 1)?;
    let expected_len = ast_find_len_compare(program, "payload");
    let has_linear_seed_stream = ast_contains_name(program, "stored_sum")
        && ast_contains_name(program, "stored_xor")
        && ast_contains_name(program, "seed")
        && ast_contains_name(program, "step");
    Some(FreyaCarrierSpec {
        filename,
        expected_len,
        has_linear_seed_stream,
    })
}

/// Detect an invertible `xor-rotate-feedback` primitive declared by `format` and return
/// `TransformSpec::Hook` parameters for `ws_xor_rotate_feedback`.
#[must_use]
pub fn detect_xor_rotate_feedback_primitive(format: &Format) -> Option<BTreeMap<String, String>> {
    let primitives = format.definition()["primitives"].as_object()?;
    let binding = primitives
        .values()
        .find(|p| p["algorithm"].as_str() == Some("xor-rotate-feedback"))?;
    let p = &binding["parameters"];
    let bits = p["bits"].as_u64()?;
    let feedback_bit = p["feedback_bit"].as_u64()?;
    let xor_mask = p["xor_mask"].as_u64()?;
    let max_rounds = p["max_rounds"].as_u64()?;
    let word_bytes = match bits {
        8 => 1u64,
        16 => 2u64,
        32 => 4u64,
        64 => 8u64,
        _ => return None,
    };
    let word_count = max_rounds.checked_add(1)?;
    let length = word_count.checked_mul(word_bytes)?;

    let mut params = BTreeMap::new();
    params.insert("bits".into(), bits.to_string());
    params.insert("feedback_bit".into(), feedback_bit.to_string());
    params.insert("xor_mask".into(), xor_mask.to_string());
    params.insert("max_rounds".into(), max_rounds.to_string());
    params.insert("rounds_base".into(), "0".into());
    params.insert("rounds_step".into(), "1".into());
    params.insert("endian".into(), "little".into());
    params.insert("offset".into(), "0".into());
    params.insert("length".into(), length.to_string());
    Some(params)
}

/// Detect external lookup table keys requested via `input_table("<KEY>")` in `format`'s program.
#[must_use]
pub fn detect_input_table_keys(format: &Format) -> Vec<String> {
    let mut keys = Vec::new();
    ast_collect_call_str_args(&format.definition()["program"], "input_table", 0, &mut keys);
    keys
}

struct SlottedRecordLayout {
    slot_count: usize,
    stride: usize,
    record_len: usize,
    marker: u16,
    stored_offset: usize,
    covered_len: usize,
    checksum_name: String,
}

fn detect_tier5_slotted_layout(format: &Format) -> Option<SlottedRecordLayout> {
    if !format.fields.is_empty() || detect_freya_carrier(format).is_some() {
        return None;
    }
    let body = format.definition()["program"]["body"].as_array()?;
    let decode_fn = body.iter().find(|n| {
        n["t"].as_str() == Some("FunctionDef") && n["name"].as_str() == Some("decode_image")
    })?;
    let fn_body = decode_fn["body"].as_array()?;
    let for_node = fn_body.iter().find(|n| n["t"].as_str() == Some("For"))?;
    let slot_count = for_node["iter"]["args"].as_array()?.first()?["value"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())?;
    let loop_body = for_node["body"].as_array()?;

    let mut stride = None;
    let mut record_len = None;
    let mut stored_offset = None;
    let mut checksum_name = None;
    let mut covered_len = None;
    let mut marker = None;

    fn find_marker_neq(node: &Json) -> Option<u16> {
        match node {
            Json::Object(map) => {
                if map.get("t").and_then(Json::as_str) == Some("Compare")
                    && map["left"]["id"].as_str() == Some("marker")
                {
                    if let Some(v) = map["comparators"]
                        .as_array()
                        .and_then(|c| c.first())
                        .and_then(|c| c["value"].as_u64())
                        .and_then(|v| u16::try_from(v).ok())
                    {
                        return Some(v);
                    }
                }
                map.values().find_map(find_marker_neq)
            }
            Json::Array(items) => items.iter().find_map(find_marker_neq),
            _ => None,
        }
    }

    for stmt in loop_body {
        if stmt["t"].as_str() == Some("Assign") {
            let target = stmt["targets"]
                .as_array()
                .and_then(|t| t.first())
                .and_then(|t| t["id"].as_str());
            match target {
                Some("base") => {
                    stride = stmt["value"]["right"]["value"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok());
                }
                Some("record") => {
                    record_len = stmt["value"]["slice"]["upper"]["right"]["value"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok());
                }
                Some("stored") => {
                    stored_offset = stmt["value"]["value"]["args"]
                        .as_array()
                        .and_then(|a| a.get(2))
                        .and_then(|a| a["value"].as_u64())
                        .and_then(|v| usize::try_from(v).ok());
                }
                Some("computed") => {
                    let args = stmt["value"]["args"].as_array()?;
                    checksum_name = args.first()?.get("value")?.as_str().map(str::to_owned);
                    covered_len = args
                        .get(1)?
                        .get("slice")?
                        .get("upper")?
                        .get("value")?
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok());
                }
                _ => {}
            }
        } else if marker.is_none() {
            marker = find_marker_neq(stmt);
        }
    }

    Some(SlottedRecordLayout {
        slot_count,
        stride: stride?,
        record_len: record_len?,
        marker: marker?,
        stored_offset: stored_offset?,
        covered_len: covered_len?,
        checksum_name: checksum_name?,
    })
}

fn detect_tier7_sum16_checksum(format: &Format) -> Option<ChecksumSpec> {
    let body = format.definition()["program"]["body"].as_array()?;
    let mut char_ranges = Vec::new();
    for stmt in body {
        if stmt["t"].as_str() == Some("Assign")
            && stmt["targets"]
                .as_array()
                .and_then(|t| t.first())
                .and_then(|t| t["id"].as_str())
                == Some("CHAR_RANGES")
        {
            if let Some(elts) = stmt["value"]["elts"].as_array() {
                for elt in elts {
                    if let Some(off) = elt["value"].as_u64().and_then(|v| usize::try_from(v).ok()) {
                        char_ranges.push(ByteRange::new(off, off + 10));
                    }
                }
            }
        }
    }
    if char_ranges.is_empty() {
        return None;
    }
    let mut covered_ranges = vec![ByteRange::new(38, 46)];
    covered_ranges.extend(char_ranges);
    Some(ChecksumSpec {
        name: "header_and_char_sum16".into(),
        algorithm: ChecksumAlgorithm::Sum16,
        covered_ranges,
        stored_offset: 46,
        stored_width: 2,
        endian: Some(Endian::Little),
        zero_stored_field: false,
        seed: None,
        xor_out: None,
        condition: None,
    })
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclarativeRuleSet {
    #[serde(default)]
    outer_guards: Vec<GuardSpec>,
    #[serde(default)]
    any_outer_guards: Vec<Vec<GuardSpec>>,
    #[serde(default)]
    inner_guards: Vec<GuardSpec>,
    #[serde(default)]
    transforms: Vec<TransformSpec>,
    #[serde(default)]
    checksums: Vec<ChecksumSpec>,
    #[serde(default)]
    slot_non_blank: BTreeMap<String, ByteRange>,
    #[serde(default)]
    slot_guards: BTreeMap<String, Vec<GuardSpec>>,
    #[serde(default)]
    validator_hook: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclarativeSchemaRules {
    #[serde(default)]
    repair_markers: Vec<RepairMarker>,
    #[serde(default)]
    outer_guards: Vec<GuardSpec>,
    #[serde(default)]
    any_outer_guards: Vec<Vec<GuardSpec>>,
    #[serde(default)]
    inner_guards: Vec<GuardSpec>,
    #[serde(default)]
    transforms: Vec<TransformSpec>,
    #[serde(default)]
    checksums: Vec<ChecksumSpec>,
    #[serde(default)]
    slot_non_blank: BTreeMap<String, ByteRange>,
    #[serde(default)]
    slot_guards: BTreeMap<String, Vec<GuardSpec>>,
    #[serde(default)]
    validator_hook: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    cjk_encoding: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    repair_supported: Option<bool>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    by_size: BTreeMap<usize, DeclarativeRuleSet>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairMarker {
    #[serde(default)]
    size: Option<usize>,
    selector_offset: usize,
    selector: Vec<u8>,
    offset: usize,
    bytes: Vec<u8>,
    #[serde(default)]
    single_bit: bool,
    #[serde(default)]
    checksum: Option<String>,
}

fn parse_declarative_schema_rules(format: &Format) -> Result<Option<DeclarativeSchemaRules>> {
    let Some(raw) = format.definition().get("schema_rules") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let parsed: DeclarativeSchemaRules = serde_json::from_value(raw.clone()).map_err(|e| {
        bad(format!(
            "invalid declarative schema_rules for {}: {e}",
            format.id
        ))
    })?;
    Ok(Some(parsed))
}

fn guard_fits_len(guard: &GuardSpec, len: usize) -> bool {
    match guard {
        GuardSpec::Magic { offset, bytes } => {
            offset.checked_add(bytes.len()).is_some_and(|e| e <= len)
        }
        GuardSpec::ExactSize { bytes } => *bytes == len,
        GuardSpec::MinSize { bytes } => *bytes <= len,
        GuardSpec::Version { offset, width, .. } => offset
            .checked_add(width.byte_len())
            .is_some_and(|e| e <= len),
        GuardSpec::AnyOf { groups } => groups
            .iter()
            .any(|group| group.iter().all(|g| guard_fits_len(g, len))),
        GuardSpec::AllOf { guards } => guards.iter().all(|g| guard_fits_len(g, len)),
        GuardSpec::NonBlank { range, .. } => range.start < range.end && range.end <= len,
        _ => true,
    }
}

fn guard_rejects_byte(guard: &GuardSpec, target: u8) -> bool {
    match guard {
        GuardSpec::Magic { bytes, .. } => bytes.iter().any(|&b| b != target),
        GuardSpec::NonBlank { range, blank_bytes } => {
            range.start < range.end && blank_bytes.contains(&target)
        }
        GuardSpec::AllOf { guards } => guards.iter().any(|g| guard_rejects_byte(g, target)),
        GuardSpec::AnyOf { groups } => {
            !groups.is_empty()
                && groups
                    .iter()
                    .all(|group| group.iter().any(|g| guard_rejects_byte(g, target)))
        }
        _ => false,
    }
}

fn combine_guard(existing: Option<GuardSpec>, extra: Vec<GuardSpec>) -> Option<GuardSpec> {
    let mut all = Vec::new();
    if let Some(prev) = existing {
        all.push(prev);
    }
    all.extend(extra);
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(GuardSpec::all_of(all)),
    }
}

fn attach_slot_conditions(
    cs: &mut ChecksumSpec,
    slot_non_blank: &BTreeMap<String, ByteRange>,
    slot_guards: &BTreeMap<String, Vec<GuardSpec>>,
) {
    let mut extra = Vec::new();
    if let Some(&range) = slot_non_blank.get(&cs.name) {
        extra.push(GuardSpec::non_blank(range, [0x00, 0xFF]));
    }
    if let Some(guards) = slot_guards.get(&cs.name) {
        extra.extend(guards.iter().cloned());
    }
    cs.condition = combine_guard(cs.condition.take(), extra);
}

fn checksum_fits_len(spec: &ChecksumSpec, len: usize) -> bool {
    spec.stored_offset
        .checked_add(spec.stored_width)
        .is_some_and(|e| e <= len)
        && spec.covered_ranges.iter().all(|r| r.end <= len)
        && spec
            .condition
            .as_ref()
            .is_none_or(|g| guard_fits_len(g, len))
}

fn parse_cjk_encoding_str(s: &str) -> Option<TextEncoding> {
    let lower = s.to_ascii_lowercase();
    if lower.contains("cp932") {
        Some(TextEncoding::Cp932)
    } else if lower.contains("euc_jp") || lower.contains("euc-jp") {
        Some(TextEncoding::EucJp)
    } else if lower.contains("shift_jis") || lower.contains("shift-jis") {
        Some(TextEncoding::ShiftJis)
    } else {
        None
    }
}

fn json_detect_cjk_encoding(val: &Json) -> Option<TextEncoding> {
    match val {
        Json::String(s) => parse_cjk_encoding_str(s),
        Json::Array(items) => items.iter().find_map(json_detect_cjk_encoding),
        Json::Object(map) => map.values().find_map(json_detect_cjk_encoding),
        _ => None,
    }
}

/// Detect the primary Japanese text encoding declared by a save definition, if any.
/// Reads declarative `schema_rules.cjk_encoding` first without touching `program`.
#[must_use]
pub fn detect_cjk_encoding(format: &Format) -> Option<TextEncoding> {
    if let Some(raw_rules) = format.definition().get("schema_rules") {
        if raw_rules.is_object() {
            return raw_rules
                .get("cjk_encoding")
                .and_then(Json::as_str)
                .and_then(parse_cjk_encoding_str);
        }
    }
    json_detect_cjk_encoding(&format.definition()["program"])
}

/// Classify `format` into its structural migration tier (Tiers 1–8 covering all 193 definitions).
#[must_use]
pub fn migration_tier(format: &Format) -> MigrationTier {
    if detect_freya_carrier(format).is_some() {
        return MigrationTier::Tier8FreyaCarrier;
    }
    if format.fields.is_empty() {
        return MigrationTier::Tier5ProgramOnly;
    }
    if detect_xor_rotate_feedback_primitive(format).is_some() {
        return MigrationTier::Tier6BitFeedbackCipher;
    }
    if !detect_input_table_keys(format).is_empty() {
        return MigrationTier::Tier7ExternalTable;
    }
    if detect_cjk_encoding(format).is_some() {
        return MigrationTier::Tier3CjkText;
    }
    if !format.copy_groups().is_empty() {
        return MigrationTier::Tier2CopyGroup;
    }
    if format.definition()["checksums"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        return MigrationTier::Tier1ChecksumBound;
    }
    MigrationTier::Tier4DeclarativeInline
}

/// Determine whether a declarative field represents a direct CJK fixed-length string
/// (excluding byte-swapped 16-bit word-order encodings) and return its [`TextEncoding`].
#[must_use]
pub fn cjk_field_encoding(
    field: &Field,
    format_cjk: Option<&TextEncoding>,
) -> Option<TextEncoding> {
    if field.size == 0 {
        return None;
    }
    let lower = field.encoding.to_ascii_lowercase();
    if lower.contains("word") {
        return None;
    }
    if lower.contains("cp932") {
        return Some(TextEncoding::Cp932);
    }
    if lower.contains("euc_jp") || lower.contains("euc-jp") {
        return Some(TextEncoding::EucJp);
    }
    if lower.contains("sjis") || lower.contains("shift-jis") || lower.contains("shift_jis") {
        return Some(format_cjk.cloned().unwrap_or(TextEncoding::ShiftJis));
    }
    None
}

fn build_field_spec(
    name: String,
    field: &Field,
    constraint: Option<&Constraint>,
    raw_field: Option<&Json>,
    apply_constraints: bool,
    format_cjk: Option<&TextEncoding>,
    enable_text_fields: bool,
) -> FieldSpec {
    let (field_type, endian) = match (field.size, field.encoding.as_str()) {
        (1, "u8") => (FieldType::U8, Some(Endian::Little)),
        (2, "u16le") => (FieldType::U16, Some(Endian::Little)),
        (4, "u32le") => (FieldType::U32, Some(Endian::Little)),
        _ => match constraint {
            Some(Constraint::PackedBcd {
                digits, byte_order, ..
            }) if apply_constraints => (
                FieldType::PackedBcd {
                    bytes: field.size,
                    digits: Some(*digits),
                },
                Some(if byte_order == "big" {
                    Endian::Big
                } else {
                    Endian::Little
                }),
            ),
            _ => {
                if enable_text_fields {
                    if let Some(encoding) = cjk_field_encoding(field, format_cjk) {
                        (
                            FieldType::FixedString {
                                len: field.size,
                                encoding,
                                pad: 0,
                                trim: true,
                                on_error: TextErrorPolicy::Replace,
                            },
                            None,
                        )
                    } else {
                        (FieldType::Bytes { len: field.size }, None)
                    }
                } else {
                    (FieldType::Bytes { len: field.size }, None)
                }
            }
        },
    };

    let mut spec = FieldSpec::new(name, field.offset, field_type);
    spec.endian = endian;

    if apply_constraints {
        if let Some(policy) = constraint {
            match policy {
                Constraint::UnsignedRange { minimum, maximum } => {
                    spec.bounds = Some(Bounds {
                        min: Some(*minimum as f64),
                        max: Some(*maximum as f64),
                    });
                }
                Constraint::Enum { values } => {
                    spec.allowed_values = Some(values.iter().map(|&v| v as i64).collect());
                }
                Constraint::PackedBcd {
                    minimum, maximum, ..
                } => {
                    spec.bounds = Some(Bounds {
                        min: Some(*minimum as f64),
                        max: Some(*maximum as f64),
                    });
                }
            }
        }
    }

    if let Some(raw) = raw_field {
        let label = raw["meaning"].as_str().map(str::to_owned);
        let confidence = raw["confidence"].as_str().map(str::to_owned);
        let evidence = raw["evidence"].as_str().map(str::to_owned);
        if label.is_some() || confidence.is_some() || evidence.is_some() {
            spec.ui = Some(FieldUiMeta {
                label,
                editable: true,
                confidence,
                evidence,
                display: None,
            });
        }
    }

    spec
}

fn is_internal_eeprom_medium(medium: &str) -> bool {
    let lower = medium.to_ascii_lowercase();
    lower.contains("internal") || lower.contains("console") || lower.contains("ieep")
}

pub(crate) fn field_matches_image_len(format: &Format, field: &Field, image_len: usize) -> bool {
    let Some(end) = field.offset.checked_add(field.size) else {
        return false;
    };
    if end > image_len {
        return false;
    }
    let media = format.definition()["media"].as_array();
    let Some(media) = media else {
        return true;
    };
    let len_u64 = image_len as u64;
    let matches_internal = media.iter().any(|m| {
        m["kind"].as_str() == Some("internal-eeprom")
            && m["sizes"]
                .as_array()
                .is_some_and(|s| s.iter().any(|v| v.as_u64() == Some(len_u64)))
    });
    let matches_cartridge = media.iter().any(|m| {
        matches!(
            m["kind"].as_str(),
            Some("cartridge-sram" | "cartridge-eeprom")
        ) && m["sizes"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v.as_u64() == Some(len_u64)))
    });
    match (matches_internal, matches_cartridge) {
        (true, false) => is_internal_eeprom_medium(&field.medium),
        // The primary image is the cartridge even when the console EEPROM
        // has the same size. Its registry fields would overlap slot data.
        (_, true) => !is_internal_eeprom_medium(&field.medium),
        _ => true,
    }
}

fn translate_freya_carrier(format: &Format, carrier: &FreyaCarrierSpec) -> Result<SchemaDoc> {
    let mut tags = vec![
        "tier:8".to_owned(),
        format!("carrier:freya-softfs:{}", carrier.filename),
    ];
    if ast_contains_str_ci(&format.definition()["program"], "sha256") {
        tags.push("digest:sha256".to_owned());
    }
    tags.push(if format.repair_supported() {
        "repair:supported".to_owned()
    } else {
        "repair:decode_only".to_owned()
    });

    let mut outer_guards = Vec::new();
    let mut transforms = Vec::new();
    let mut fields = Vec::new();
    let mut checksums = Vec::new();

    if let Some(expected_len) = carrier.expected_len {
        outer_guards.push(GuardSpec::ExactSize {
            bytes: expected_len,
        });
        if carrier.has_linear_seed_stream && expected_len >= 4 {
            let mut params = BTreeMap::new();
            params.insert("offset".into(), "3".into());
            params.insert("seed_offset".into(), "2".into());
            params.insert("base_add".into(), "76".into());
            params.insert("step_mask".into(), "127".into());
            params.insert("step_bias".into(), "64".into());
            params.insert("index_base".into(), "1".into());
            transforms.push(TransformSpec::Hook {
                name: "ws_linear_seed_stream".into(),
                params,
            });
            fields.push(FieldSpec::new("stored_sum", 0, FieldType::U8));
            fields.push(FieldSpec::new("stored_xor", 1, FieldType::U8));
            fields.push(FieldSpec::new("seed", 2, FieldType::U8));
            fields.push(FieldSpec::new(
                "payload",
                3,
                FieldType::Bytes {
                    len: expected_len - 3,
                },
            ));
            let mut sum_params = BTreeMap::new();
            sum_params.insert("seed".into(), SchemaValue::UInt(855));
            checksums.push(ChecksumSpec {
                name: "stored_sum".into(),
                algorithm: ChecksumAlgorithm::Hook {
                    name: "ws_sub8".into(),
                    params: Some(SchemaValue::Object(sum_params)),
                },
                covered_ranges: vec![ByteRange::new(3, expected_len)],
                stored_offset: 0,
                stored_width: 1,
                endian: Some(Endian::Little),
                zero_stored_field: false,
                seed: None,
                xor_out: None,
                condition: None,
            });
            checksums.push(ChecksumSpec {
                name: "stored_xor".into(),
                algorithm: ChecksumAlgorithm::Xor8,
                covered_ranges: vec![ByteRange::new(3, expected_len)],
                stored_offset: 1,
                stored_width: 1,
                endian: Some(Endian::Little),
                zero_stored_field: false,
                seed: Some(697 & 0xFF),
                xor_out: None,
                condition: None,
            });
        } else {
            fields.push(FieldSpec::new(
                "payload",
                0,
                FieldType::Bytes { len: expected_len },
            ));
        }
    }

    Ok(SchemaDoc {
        schema_version: SCHEMA_VERSION_1.into(),
        id: format.id.clone(),
        endian: Endian::Little,
        coverage: CoverageMode::Sparse,
        outer_guards,
        transforms,
        inner_guards: Vec::new(),
        slots: Vec::new(),
        body: BodySpec::SparseFields { fields },
        checksums,
        metadata: SchemaMetadata {
            description: None,
            provenance: format.definition()["schema"].as_str().map(str::to_owned),
            confidence: None,
            tags,
            validator_hook: None,
        },
    })
}

fn translate_definition(format: &Format, filter_len: Option<usize>) -> Result<SchemaDoc> {
    if let Some(carrier) = detect_freya_carrier(format) {
        return translate_freya_carrier(format, &carrier);
    }

    let raw_fields = format.definition()["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let names = canonical_field_names(&format.fields);
    let format_cjk = detect_cjk_encoding(format);

    let mut included_indices = HashSet::new();
    let mut field_specs = Vec::with_capacity(format.fields.len());
    for (idx, field) in format.fields.iter().enumerate() {
        if let Some(len) = filter_len {
            if !field_matches_image_len(format, field, len) {
                continue;
            }
        }
        included_indices.insert(idx);
        let constraint = format.field_constraint(idx);
        field_specs.push(build_field_spec(
            names[idx].clone(),
            field,
            constraint,
            raw_fields.get(idx),
            true,
            format_cjk.as_ref(),
            true,
        ));
    }

    let mut slots = Vec::new();
    let mut copy_group_fields = HashSet::new();
    let eligible_groups: Vec<&crate::CopyGroup> = format
        .copy_groups()
        .iter()
        .filter(|g| g.fields.iter().all(|idx| included_indices.contains(idx)))
        .collect();
    for (gi, group) in eligible_groups.iter().enumerate() {
        // Skip nested sub-groups whose slots are strictly subsumed by an enclosing
        // CopyGroup with identical relative offsets across every mirror slot;
        // syncing the enclosing CopyGroup already mirrors all nested sub-fields.
        let subsumed = eligible_groups.iter().enumerate().any(|(pi, parent)| {
            if pi == gi || parent.fields.len() != group.fields.len() {
                return false;
            }
            let mut rel_offset: Option<usize> = None;
            for (&child_idx, &parent_idx) in group.fields.iter().zip(&parent.fields) {
                let c = &format.fields[child_idx];
                let p = &format.fields[parent_idx];
                if c.offset < p.offset || c.offset + c.size > p.offset + p.size {
                    return false;
                }
                if c.offset == p.offset && c.size == p.size {
                    return false;
                }
                let rel = c.offset - p.offset;
                match rel_offset {
                    None => rel_offset = Some(rel),
                    Some(prev) if prev != rel => return false,
                    _ => {}
                }
            }
            rel_offset.is_some()
        });
        if subsumed {
            continue;
        }
        for &idx in &group.fields {
            let f = &format.fields[idx];
            copy_group_fields.insert(idx);
            slots.push(SlotSpec {
                name: names[idx].clone(),
                offset: f.offset,
                length: f.size,
                copy_group: Some(group.name.clone()),
            });
        }
    }

    if let Some(blocks) = format.definition()["blocks"].as_array() {
        for (block_idx, block) in blocks.iter().enumerate() {
            if let Some(field_idx) = block["field"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
            {
                if included_indices.contains(&field_idx) && !copy_group_fields.contains(&field_idx)
                {
                    let f = &format.fields[field_idx];
                    slots.push(SlotSpec {
                        name: format!("block_{block_idx}_{}", names[field_idx]),
                        offset: f.offset,
                        length: f.size,
                        copy_group: None,
                    });
                }
            }
        }
    }

    let mut checksums = Vec::new();
    let mut transforms = Vec::new();
    let mut validator_hook = None;
    let mut tags = Vec::new();

    let tier = migration_tier(format);
    let tier_tag = match tier {
        MigrationTier::Tier1ChecksumBound => "tier:1",
        MigrationTier::Tier2CopyGroup => "tier:2",
        MigrationTier::Tier3CjkText => "tier:3",
        MigrationTier::Tier4DeclarativeInline => "tier:4",
        MigrationTier::Tier5ProgramOnly => "tier:5",
        MigrationTier::Tier6BitFeedbackCipher => "tier:6",
        MigrationTier::Tier7ExternalTable => "tier:7",
        MigrationTier::Tier8FreyaCarrier => "tier:8",
    };
    tags.push(tier_tag.to_owned());
    tags.push(if format.repair_supported() {
        "repair:supported".to_owned()
    } else {
        "repair:decode_only".to_owned()
    });

    // Tier 5: synthesize declarative slot fields and conditional checksums for program-only layouts.
    if let Some(layout) = detect_tier5_slotted_layout(format) {
        let marker_bytes = layout.marker.to_le_bytes().to_vec();
        let binding = format.definition()["checksums"].get(&layout.checksum_name);
        for slot_idx in 0..layout.slot_count {
            let base = slot_idx * layout.stride;
            let payload_len = layout.stored_offset.saturating_sub(2);
            slots.push(SlotSpec {
                name: format!("slot{slot_idx}"),
                offset: base,
                length: layout.record_len,
                copy_group: None,
            });
            field_specs.push(FieldSpec::new(
                format!("slot{slot_idx}_marker"),
                base,
                FieldType::U16,
            ));
            if payload_len > 0 {
                field_specs.push(FieldSpec::new(
                    format!("slot{slot_idx}_payload"),
                    base + 2,
                    FieldType::Bytes { len: payload_len },
                ));
            }
            field_specs.push(FieldSpec::new(
                format!("slot{slot_idx}_checksum"),
                base + layout.stored_offset,
                FieldType::U16,
            ));
            if let Some(binding) = binding {
                let mut spec = checksum_spec_from_binding_conditional(
                    &layout.checksum_name,
                    binding,
                    vec![ByteRange::new(base, base + layout.covered_len)],
                    base + layout.stored_offset,
                    false,
                    Some(GuardSpec::Magic {
                        offset: base,
                        bytes: marker_bytes.clone(),
                    }),
                )?;
                spec.name = format!("slot{slot_idx}_{}", layout.checksum_name);
                checksums.push(spec);
            }
        }
    }

    // Tier 6: wire invertible bit-feedback word cipher transform and inner XOR-complement checksum.
    if let Some(xform_params) = detect_xor_rotate_feedback_primitive(format) {
        let length = xform_params
            .get("length")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(128);
        let word_bytes = xform_params
            .get("bits")
            .and_then(|s| s.parse::<usize>().ok())
            .map(|b| b / 8)
            .unwrap_or(2);
        transforms.push(TransformSpec::Hook {
            name: "ws_xor_rotate_feedback".into(),
            params: xform_params,
        });
        if word_bytes == 2 && length >= 4 {
            let ck_offset = length - 2;
            checksums.push(ChecksumSpec {
                name: "xor16_complement".into(),
                algorithm: ChecksumAlgorithm::Xor16,
                covered_ranges: vec![ByteRange::new(0, ck_offset)],
                stored_offset: ck_offset,
                stored_width: 2,
                endian: Some(Endian::Little),
                zero_stored_field: false,
                seed: None,
                xor_out: Some(0xFFFF),
                condition: None,
            });
        }
    }

    // Tier 7: wire external lookup table validator hook and multi-range Sum16 checksum.
    let input_tables = detect_input_table_keys(format);
    if let Some(first_table) = input_tables.first() {
        tags.push(format!("external_table:{first_table}"));
        validator_hook = Some(format!("ws_external_table_hash:{first_table}"));
        if let Some(spec) = detect_tier7_sum16_checksum(format) {
            checksums.push(spec);
        }
    }

    if let Some(raw_checksums) = format.definition()["checksums"].as_object() {
        for (name, binding) in raw_checksums {
            let translated = translate_checksum_binding(name, binding)?;
            tags.push(format!("checksum:{name}"));
            if let (Some(ranges), Some(stored_offset)) = (
                binding.get("covered_ranges").and_then(Json::as_array),
                binding
                    .get("stored_offset")
                    .and_then(Json::as_u64)
                    .and_then(|v| usize::try_from(v).ok()),
            ) {
                let mut parsed_ranges = Vec::with_capacity(ranges.len());
                for r in ranges {
                    let start = r["start"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| bad("checksum range start"))?;
                    let end = r["end"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| bad("checksum range end"))?;
                    parsed_ranges.push(ByteRange::new(start, end));
                }
                let zero_stored_field = binding["zero_stored_field"].as_bool().unwrap_or(false);
                let condition = match binding.get("condition") {
                    Some(cond) if !cond.is_null() => Some(
                        serde_json::from_value::<GuardSpec>(cond.clone())
                            .map_err(|e| bad(format!("checksum condition `{name}`: {e}")))?,
                    ),
                    _ => None,
                };
                checksums.push(ChecksumSpec {
                    name: translated.name,
                    algorithm: translated.algorithm,
                    covered_ranges: parsed_ranges,
                    stored_offset,
                    stored_width: translated.stored_width,
                    endian: Some(translated.endian),
                    zero_stored_field,
                    seed: translated.seed,
                    xor_out: translated.xor_out,
                    condition,
                });
            }
        }
    }

    if let Some(raw_records) = format.definition()["records"].as_array() {
        for rec in raw_records {
            if let Some(rec_name) = rec["name"].as_str() {
                tags.push(format!("record:{rec_name}"));
            }
        }
    }

    if let Some(raw_primitives) = format.definition()["primitives"].as_object() {
        for (prim_name, prim) in raw_primitives {
            if let Some(alg) = prim["algorithm"].as_str() {
                tags.push(format!("primitive:{prim_name}:{alg}"));
            }
        }
    }

    let mut outer_guards = Vec::new();
    let mut inner_guards = Vec::new();
    if let Some(len) = filter_len {
        outer_guards.push(GuardSpec::ExactSize { bytes: len });
    } else if let Some(min_size) = format.definition()["media"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["sizes"].as_array())
        .flatten()
        .filter_map(Json::as_u64)
        .filter_map(|v| usize::try_from(v).ok())
        .min()
    {
        outer_guards.push(GuardSpec::MinSize { bytes: min_size });
    }

    if let Some(rules) = parse_declarative_schema_rules(format)? {
        for tag in rules.tags {
            if !tags.iter().any(|existing| existing == &tag) {
                tags.push(tag);
            }
        }
        let selected = filter_len.and_then(|len| rules.by_size.get(&len));
        if let Some(sized) = selected {
            outer_guards.extend(sized.outer_guards.iter().cloned());
            if !sized.any_outer_guards.is_empty() {
                outer_guards.push(GuardSpec::any_of(sized.any_outer_guards.clone()));
            }
            inner_guards.extend(sized.inner_guards.iter().cloned());
            transforms.extend(sized.transforms.iter().cloned());
            for mut cs in sized.checksums.iter().cloned() {
                attach_slot_conditions(&mut cs, &sized.slot_non_blank, &sized.slot_guards);
                checksums.push(cs);
            }
            if validator_hook.is_none() {
                validator_hook.clone_from(&sized.validator_hook);
            }
        } else {
            for g in rules.outer_guards {
                if filter_len.is_none_or(|len| guard_fits_len(&g, len)) {
                    outer_guards.push(g);
                }
            }
            if !rules.any_outer_guards.is_empty() {
                let groups: Vec<Vec<GuardSpec>> = rules
                    .any_outer_guards
                    .into_iter()
                    .filter(|group| {
                        filter_len.is_none_or(|len| group.iter().all(|g| guard_fits_len(g, len)))
                    })
                    .collect();
                outer_guards.push(GuardSpec::any_of(groups));
            }
            for g in rules.inner_guards {
                if filter_len.is_none_or(|len| guard_fits_len(&g, len)) {
                    inner_guards.push(g);
                }
            }
            transforms.extend(rules.transforms);
            for mut cs in rules.checksums {
                attach_slot_conditions(&mut cs, &rules.slot_non_blank, &rules.slot_guards);
                if filter_len.is_none_or(|len| checksum_fits_len(&cs, len)) {
                    checksums.push(cs);
                }
            }
            if validator_hook.is_none() {
                validator_hook = rules.validator_hook;
            }
        }
    } else {
        let program = &format.definition()["program"];
        if ast_contains_str_ci(program, "crc32") {
            tags.push("digest:crc32".to_owned());
        }
        if ast_contains_str_ci(program, "sha256") {
            tags.push("digest:sha256".to_owned());
        }
        if ast_contains_str_ci(program, "sha1") {
            tags.push("digest:sha1".to_owned());
        }
        if ast_contains_str_ci(program, "scramble") {
            tags.push("transform:scramble_words".to_owned());
        }
    }

    if let Some(ref cjk) = format_cjk {
        let label = match cjk {
            TextEncoding::ShiftJis => "shift_jis",
            TextEncoding::Cp932 => "cp932",
            TextEncoding::EucJp => "euc_jp",
            _ => "cjk",
        };
        tags.push(format!("cjk:{label}"));
    }

    if validator_hook.is_none() {
        let rejects_zero = outer_guards.iter().any(|g| guard_rejects_byte(g, 0x00));
        let rejects_ff = outer_guards.iter().any(|g| guard_rejects_byte(g, 0xFF));
        if !(rejects_zero && rejects_ff) {
            validator_hook = Some("ws_non_blank".to_owned());
        }
    }

    Ok(SchemaDoc {
        schema_version: SCHEMA_VERSION_1.into(),
        id: format.id.clone(),
        endian: Endian::Little,
        coverage: CoverageMode::Sparse,
        outer_guards,
        transforms,
        inner_guards,
        slots,
        body: BodySpec::SparseFields {
            fields: field_specs,
        },
        checksums,
        metadata: SchemaMetadata {
            description: None,
            provenance: format.definition()["schema"].as_str().map(str::to_owned),
            confidence: None,
            tags,
            validator_hook,
        },
    })
}

/// Translate a `ws-saves` declarative [`Format`] into a valid `formatkit.schema/1`
/// [`SchemaDoc`] with [`CoverageMode::Sparse`].
pub fn def_to_schema_doc(format: &Format) -> Result<SchemaDoc> {
    translate_definition(format, None)
}

/// Translate a `ws-saves` declarative [`Format`] filtered to the medium matching `image_len`.
pub fn def_to_schema_doc_for_len(format: &Format, image_len: usize) -> Result<SchemaDoc> {
    translate_definition(format, Some(image_len))
}

/// Read a single fixed-stride record slice at `start + index * width` using
/// `formatkit_layout::RuntimeFixedRecords`, replacing the legacy static width dispatcher.
pub fn read_record_slice(bytes: &[u8], start: usize, width: usize, index: usize) -> Result<&[u8]> {
    if width == 0 {
        return Err(CoreError::Malformed("record width must be nonzero".into()));
    }
    let count = index
        .checked_add(1)
        .ok_or_else(|| CoreError::Malformed("record offset overflow".into()))?;
    let span = count
        .checked_mul(width)
        .ok_or_else(|| CoreError::Malformed("record offset overflow".into()))?;
    let region = bytes_at(bytes, start, span)?;
    let table =
        RuntimeFixedRecords::new(region, width).map_err(|e| CoreError::Malformed(e.to_string()))?;
    table
        .get(index)
        .ok_or_else(|| CoreError::Malformed("record index out of bounds".into()))
}

/// Translate one declared record layout in `format.definition()["records"]` into
/// a [`SchemaDoc`] using [`BodySpec::RecordTable`].
pub fn record_to_schema_doc(
    format: &Format,
    record_name: &str,
    start_offset: usize,
    count: CountSpec,
) -> Result<SchemaDoc> {
    let raw_record = format.definition()["records"]
        .as_array()
        .and_then(|arr| arr.iter().find(|r| r["name"].as_str() == Some(record_name)))
        .ok_or_else(|| bad(format!("unknown save record `{record_name}`")))?;
    let width = raw_record["width"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&w| w > 0)
        .ok_or_else(|| bad("invalid record width"))?;
    let mut fields = Vec::new();
    if let Some(raw_fields) = raw_record["fields"].as_array() {
        let mut seen = HashMap::<String, usize>::new();
        for rf in raw_fields {
            let base_name = rf["name"]
                .as_str()
                .ok_or_else(|| bad("record field name"))?
                .to_owned();
            let occurrence = seen.entry(base_name.clone()).or_insert(0);
            let field_name = if *occurrence == 0 {
                base_name
            } else {
                format!("{base_name}#{}", *occurrence)
            };
            *occurrence += 1;

            let offset = rf["offset"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| bad("record field offset"))?;
            let size = rf["size"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| bad("record field size"))?;
            let c_type = rf["type"].as_str().unwrap_or("");
            let elem_count = rf["count"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(1);
            let stride = rf["stride"].as_u64().and_then(|v| usize::try_from(v).ok());

            let field_type = match (c_type, size, elem_count) {
                ("uint8_t" | "u8" | "char", 1, 1) => FieldType::U8,
                ("int8_t" | "i8", 1, 1) => FieldType::I8,
                ("uint16_t" | "u16", 2, 1) => FieldType::U16,
                ("int16_t" | "i16", 2, 1) => FieldType::I16,
                ("uint32_t" | "u32" | "oe_word_t", 4, 1) => FieldType::U32,
                ("int32_t" | "i32", 4, 1) => FieldType::I32,
                ("uint16_t" | "u16", _, c) if c > 1 && stride == Some(2) && c * 2 == size => {
                    FieldType::Array {
                        elem: Box::new(FieldType::U16),
                        count: c,
                        stride: Some(2),
                    }
                }
                ("uint32_t" | "u32", _, c) if c > 1 && stride == Some(4) && c * 4 == size => {
                    FieldType::Array {
                        elem: Box::new(FieldType::U32),
                        count: c,
                        stride: Some(4),
                    }
                }
                _ => FieldType::Bytes { len: size },
            };
            fields.push(FieldSpec::new(field_name, offset, field_type));
        }
    }

    Ok(SchemaDoc {
        schema_version: SCHEMA_VERSION_1.into(),
        id: format!("{}::{record_name}", format.id),
        endian: Endian::Little,
        coverage: CoverageMode::Sparse,
        outer_guards: Vec::new(),
        transforms: Vec::new(),
        inner_guards: Vec::new(),
        slots: Vec::new(),
        body: BodySpec::RecordTable {
            header_bytes: start_offset,
            trailer_bytes: 0,
            stride: width,
            count,
            terminator: None,
            fields,
            discriminator: None,
        },
        checksums: Vec::new(),
        metadata: SchemaMetadata::default(),
    })
}

fn apply_active_checksum_guard(schema: &mut SchemaDoc, require_active: bool) {
    if schema.metadata.validator_hook.as_deref() != Some("ws_any_checksum_active") {
        return;
    }
    if require_active {
        let groups: Vec<Vec<GuardSpec>> = schema
            .checksums
            .iter()
            .map(|cs| cs.condition.clone().into_iter().collect())
            .collect();
        schema.inner_guards.push(GuardSpec::any_of(groups));
    }
    schema.metadata.validator_hook = Some("ws_non_blank".to_owned());
}

/// Verify `bytes` against the schema translated from `format` (filtered to `bytes.len()`).
///
/// For Tier 8 Freya SoftFS carrier definitions, a 256 KiB SRAM image has its inner file
/// extracted via [`crate::freya::read_file`] before running `formatkit_schema::verify`.
pub fn verify_via_schema(
    format: &Format,
    bytes: &[u8],
    context: &DecodeContext,
) -> Result<VerificationReport> {
    if let Some(carrier) = detect_freya_carrier(format) {
        let schema = def_to_schema_doc(format)?;
        if bytes.len() == crate::freya::MEDIA_SIZE {
            let file = crate::freya::read_file(bytes, carrier.filename.as_bytes())?;
            let hooks = WsSaveHooks::with_context(context).with_raw_bytes(file.bytes);
            return Ok(formatkit_schema::verify(&schema, file.bytes, &hooks));
        }
        let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
        return Ok(formatkit_schema::verify(&schema, bytes, &hooks));
    }
    let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
    let mut schema = def_to_schema_doc_for_len(format, bytes.len())?;
    apply_active_checksum_guard(&mut schema, true);
    Ok(formatkit_schema::verify(&schema, bytes, &hooks))
}

/// Decode `bytes` via `formatkit-schema` using the schema translated from `format`.
///
/// For Tier 8 Freya SoftFS carrier definitions, a 256 KiB SRAM image has its inner file
/// extracted via [`crate::freya::read_file`] before running `formatkit_schema::decode`.
pub fn decode_via_schema(
    format: &Format,
    bytes: &[u8],
    context: &DecodeContext,
) -> Result<DecodedDoc> {
    if let Some(carrier) = detect_freya_carrier(format) {
        let schema = def_to_schema_doc(format)?;
        if bytes.len() == crate::freya::MEDIA_SIZE {
            let file = crate::freya::read_file(bytes, carrier.filename.as_bytes())?;
            let hooks = WsSaveHooks::with_context(context).with_raw_bytes(file.bytes);
            return formatkit_schema::decode(&schema, file.bytes, &hooks).map_err(CoreError::from);
        }
        let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
        return formatkit_schema::decode(&schema, bytes, &hooks).map_err(CoreError::from);
    }
    let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
    let mut schema = def_to_schema_doc_for_len(format, bytes.len())?;
    apply_active_checksum_guard(&mut schema, true);
    formatkit_schema::decode(&schema, bytes, &hooks).map_err(CoreError::from)
}

/// Patch `bytes` via `formatkit-schema` using the schema translated from `format`
/// (including `CopyGroup` mirror synchronization, constraint checks, checksum re-signing,
/// reversible transforms, and untouched-byte conservation).
///
/// For Tier 8 Freya SoftFS carrier definitions, a 256 KiB SRAM image has its inner file
/// extracted, patched via `formatkit_schema::patch`, and written back bit-exactly via
/// [`crate::freya::write_file`].
pub fn patch_via_schema(
    format: &Format,
    bytes: &[u8],
    edits: &[FieldEdit],
    context: &DecodeContext,
) -> Result<Vec<u8>> {
    if let Some(carrier) = detect_freya_carrier(format) {
        let schema = def_to_schema_doc(format)?;
        if bytes.len() == crate::freya::MEDIA_SIZE {
            let file = crate::freya::read_file(bytes, carrier.filename.as_bytes())?;
            let hooks = WsSaveHooks::with_context(context).with_raw_bytes(file.bytes);
            let patched_payload = formatkit_schema::patch(&schema, file.bytes, edits, &hooks)
                .map_err(CoreError::from)?;
            let mut out = bytes.to_vec();
            crate::freya::write_file(&mut out, carrier.filename.as_bytes(), &patched_payload)?;
            return Ok(out);
        }
        let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
        return formatkit_schema::patch(&schema, bytes, edits, &hooks).map_err(CoreError::from);
    }
    let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
    let mut schema = def_to_schema_doc_for_len(format, bytes.len())?;
    let deferred_active_check = !edits.is_empty()
        && schema.metadata.validator_hook.as_deref() == Some("ws_any_checksum_active");
    apply_active_checksum_guard(&mut schema, edits.is_empty());
    let patched =
        formatkit_schema::patch(&schema, bytes, edits, &hooks).map_err(CoreError::from)?;
    if deferred_active_check {
        let post_hooks = WsSaveHooks::with_context(context).with_raw_bytes(&patched);
        let mut post_schema = def_to_schema_doc_for_len(format, patched.len())?;
        apply_active_checksum_guard(&mut post_schema, true);
        return formatkit_schema::patch(&post_schema, &patched, &[], &post_hooks)
            .map_err(CoreError::from);
    }
    Ok(patched)
}

/// Repair `bytes` strictly via `formatkit-schema` with ZERO `engine.rs` fallback:
/// verifies guards, re-signs all active declarative [`ChecksumSpec`]s (honoring
/// [`ChecksumSpec::condition`] and reversible transforms), and wraps Freya SoftFS
/// carriers when present.
pub fn repair_via_schema_strict(
    format: &Format,
    bytes: &mut [u8],
    context: &DecodeContext,
) -> Result<()> {
    if format.definition()["schema_rules"]
        .get("repair_markers")
        .is_some()
    {
        let markers = parse_declarative_schema_rules(format)?
            .ok_or_else(|| bad("missing repair marker rules"))?
            .repair_markers;
        let mut candidate = bytes.to_vec();
        let mut changed_marker = false;
        for marker in markers {
            if marker.size.is_some_and(|size| size != bytes.len()) {
                continue;
            }
            if marker.selector.is_empty() || marker.bytes.is_empty() {
                return Err(bad("empty repair marker or selector"));
            }
            let original = bytes_at(bytes, marker.offset, marker.bytes.len())?;
            let selector = bytes_at(bytes, marker.selector_offset, marker.selector.len())?;
            let signature =
                marker.selector_offset == marker.offset && marker.selector == marker.bytes;
            if selector == marker.selector || (marker.single_bit && signature) {
                if original == marker.bytes {
                    continue;
                }
                if marker.single_bit
                    && original
                        .iter()
                        .zip(&marker.bytes)
                        .map(|(a, b)| (a ^ b).count_ones())
                        .sum::<u32>()
                        != 1
                {
                    continue;
                }
                let end = marker
                    .offset
                    .checked_add(marker.bytes.len())
                    .ok_or_else(|| bad("repair marker extent overflow"))?;
                candidate
                    .get_mut(marker.offset..end)
                    .ok_or_else(|| bad("repair marker outside save image"))?
                    .copy_from_slice(&marker.bytes);
                if let Some(name) = &marker.checksum {
                    let report = verify_via_schema(format, &candidate, context)?;
                    if !report
                        .checksums
                        .iter()
                        .any(|check| &check.name == name && check.ok)
                    {
                        candidate[marker.offset..end].copy_from_slice(original);
                        continue;
                    }
                }
                changed_marker = true;
            }
        }
        if changed_marker {
            let schema = def_to_schema_doc_for_len(format, candidate.len())?;
            if schema.checksums.is_empty() {
                let report = verify_via_schema(format, &candidate, context)?;
                if !report.ok {
                    return Err(bad("repaired marker failed save verification"));
                }
                bytes.copy_from_slice(&candidate);
                return Ok(());
            }
        }
        repair_checksums(format, &mut candidate, context)?;
        bytes.copy_from_slice(&candidate);
        return Ok(());
    }
    repair_checksums(format, bytes, context)
}

fn repair_checksums(format: &Format, bytes: &mut [u8], context: &DecodeContext) -> Result<()> {
    if detect_freya_carrier(format).is_some() {
        let schema = def_to_schema_doc(format)?;
        if schema.checksums.is_empty() {
            return Err(bad("schema declares no checksums for strict repair"));
        }
        let patched = patch_via_schema(format, bytes, &[], context)?;
        if patched.len() != bytes.len() {
            return Err(bad("repair changes image size"));
        }
        bytes.copy_from_slice(&patched);
        return Ok(());
    }
    let hooks = WsSaveHooks::with_context(context).with_raw_bytes(bytes);
    let mut schema = def_to_schema_doc_for_len(format, bytes.len())?;
    apply_active_checksum_guard(&mut schema, true);
    if schema.checksums.is_empty() {
        return Err(bad("schema declares no active checksums for strict repair"));
    }
    if schema.metadata.validator_hook.as_deref() == Some("ws_non_blank")
        && (bytes.iter().all(|&b| b == 0x00) || bytes.iter().all(|&b| b == 0xFF))
    {
        return Err(bad("refusing to repair blank save image"));
    }
    let patched = formatkit_schema::patch(&schema, bytes, &[], &hooks).map_err(CoreError::from)?;
    drop(hooks);
    if patched.len() != bytes.len() {
        return Err(bad("repair changes image size"));
    }
    let verify_hooks = WsSaveHooks::with_context(context).with_raw_bytes(&patched);
    let report = formatkit_schema::verify(&schema, &patched, &verify_hooks);
    if report.checksums.is_empty() {
        return Err(bad("schema declares no active checksums for strict repair"));
    }
    bytes.copy_from_slice(&patched);
    Ok(())
}

/// Convert a `formatkit_schema::Value` into a clean `serde_json::Value`.
pub fn schema_value_to_json(value: &SchemaValue) -> Json {
    value.to_json()
}

fn ws_crc16_msb_shift_inv(polynomial: u16, seed: u16, data: &[u8]) -> u16 {
    // Unaugmented MSB-first CRC-16 over `data` equals `Crc16Params` over
    // `data[..n - 2]` seeded with `Crc16(seed)([0, 0])` XORed with the final 2 bytes.
    let base = Crc16Params {
        polynomial,
        seed,
        xor_out: 0,
        reflected: false,
        swap_bytes: false,
    };
    let crc = match data {
        [] => seed,
        [b0] => base.compute(&[0]) ^ u16::from(*b0),
        [prefix @ .., b_hi, b_lo] => {
            let seeded = Crc16Params {
                seed: base.compute(&[0, 0]),
                ..base
            }
            .compute(prefix);
            seeded ^ u16::from_be_bytes([*b_hi, *b_lo])
        }
    };
    !crc
}

/// Repair `bytes` strictly via `formatkit-schema` (zero legacy fallback): re-signs
/// declarative [`ChecksumSpec`]s (honoring [`ChecksumSpec::condition`] and reversible
/// transforms) via `formatkit_schema::patch`, wrapping Freya SoftFS carriers when present.
pub fn repair_via_schema(
    format: &Format,
    bytes: &mut [u8],
    _name: &str,
    context: &DecodeContext,
) -> Result<()> {
    repair_via_schema_strict(format, bytes, context)
}

pub(crate) fn parse_packed_bcd_array_json(
    input: &[Json],
    field_size: usize,
    digits: u8,
    byte_order: &str,
    minimum: u64,
    maximum: u64,
) -> Result<u64> {
    if input.len() != field_size {
        return Err(bad("field edit extent"));
    }
    let bytes = input
        .iter()
        .map(|v| {
            v.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| bad("byte edit range"))
        })
        .collect::<Result<Vec<_>>>()?;
    let padding = bytes
        .len()
        .checked_mul(2)
        .and_then(|n| n.checked_sub(usize::from(digits)))
        .ok_or_else(|| bad("packed BCD digit extent"))?;
    let cap = 10u128
        .checked_pow(u32::from(digits))
        .and_then(|v| v.checked_sub(1))
        .ok_or_else(|| bad("packed BCD digit extent"))?;
    let endian = if byte_order == "little" {
        Endian::Little
    } else {
        Endian::Big
    };
    let numeric = decode_packed_bcd(&bytes, endian).map_err(|e| match e {
        LayoutError::Overflow { .. } => {
            if padding > 0 {
                bad("nonzero packed BCD padding digit")
            } else {
                bad("packed BCD value overflow")
            }
        }
        _ => bad("invalid packed BCD digit"),
    })?;
    if u128::from(numeric) > cap {
        return Err(bad("nonzero packed BCD padding digit"));
    }
    let mut round_trip = vec![0u8; field_size];
    encode_packed_bcd(numeric, &mut round_trip, endian)
        .map_err(|_| bad("packed BCD value overflow"))?;
    if numeric < minimum || numeric > maximum {
        return Err(bad(format!(
            "packed BCD value {numeric} is outside field constraint {minimum}..={maximum}"
        )));
    }
    Ok(numeric)
}

fn parse_packed_bcd_json(
    value: &Json,
    field_size: usize,
    digits: u8,
    byte_order: &str,
    minimum: u64,
    maximum: u64,
) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        let cap = 10u64
            .checked_pow(u32::from(digits))
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(|| bad("packed BCD digit extent"))?;
        if n > cap {
            return Err(bad("packed BCD value exceeds declared digits"));
        }
        let endian = if byte_order == "little" {
            Endian::Little
        } else {
            Endian::Big
        };
        let mut scratch = vec![0u8; field_size];
        encode_packed_bcd(n, &mut scratch, endian)
            .map_err(|_| bad("packed BCD value exceeds declared digits"))?;
        if n < minimum || n > maximum {
            return Err(bad(format!(
                "packed BCD value {n} is outside field constraint {minimum}..={maximum}"
            )));
        }
        Ok(n)
    } else {
        let input = value
            .as_array()
            .ok_or_else(|| bad("packed BCD field requires byte array"))?;
        parse_packed_bcd_array_json(input, field_size, digits, byte_order, minimum, maximum)
    }
}

fn json_to_schema_edit_value(
    field: &Field,
    constraint: Option<&Constraint>,
    value: &Json,
    skip_validation: bool,
) -> Result<SchemaValue> {
    match (field.size, field.encoding.as_str()) {
        (1, "u8") => {
            let n = value
                .as_u64()
                .ok_or_else(|| bad("field requires unsigned scalar"))?;
            u8::try_from(n).map_err(|_| bad("u8 field overflow"))?;
            Ok(SchemaValue::UInt(n))
        }
        (2, "u16le") => {
            let n = value
                .as_u64()
                .ok_or_else(|| bad("field requires unsigned scalar"))?;
            u16::try_from(n).map_err(|_| bad("u16 field overflow"))?;
            Ok(SchemaValue::UInt(n))
        }
        (4, "u32le") => {
            let n = value
                .as_u64()
                .ok_or_else(|| bad("field requires unsigned scalar"))?;
            u32::try_from(n).map_err(|_| bad("u32 field overflow"))?;
            Ok(SchemaValue::UInt(n))
        }
        _ => {
            if !skip_validation {
                if let Some(Constraint::PackedBcd {
                    digits,
                    byte_order,
                    minimum,
                    maximum,
                }) = constraint
                {
                    let numeric = parse_packed_bcd_json(
                        value, field.size, *digits, byte_order, *minimum, *maximum,
                    )?;
                    return Ok(SchemaValue::UInt(numeric));
                }
            }
            let arr = value
                .as_array()
                .ok_or_else(|| bad("field requires byte array"))?;
            if arr.len() != field.size {
                return Err(bad("field edit extent"));
            }
            let bytes = arr
                .iter()
                .map(|v| {
                    v.as_u64()
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or_else(|| bad("byte edit range"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(SchemaValue::Bytes(bytes))
        }
    }
}

/// Route `Format::set_field` / `Format::set_field_with_options` through
/// `formatkit_schema::patch` with `CoverageMode::Sparse` conservation checks,
/// preserving exact single-field edit semantics and `skip_validation` behavior.
pub(crate) fn patch_single_field_via_schema(
    format: &Format,
    bytes: &mut [u8],
    field_index: usize,
    value: &Json,
    skip_validation: bool,
) -> Result<()> {
    let field = format
        .fields
        .get(field_index)
        .ok_or_else(|| bad("unknown field index"))?;
    if !field_matches_image_len(format, field, bytes.len()) {
        return Err(bad("field outside selected save medium"));
    }
    let constraint = format.field_constraint(field_index);
    let format_cjk = detect_cjk_encoding(format);
    let use_text_field =
        value.is_string() && cjk_field_encoding(field, format_cjk.as_ref()).is_some();
    let schema_val = if use_text_field {
        SchemaValue::String(value.as_str().unwrap_or_default().to_owned())
    } else {
        json_to_schema_edit_value(field, constraint, value, skip_validation)?
    };
    let safe_name = sanitize_schema_ident(&field.name);
    let spec = build_field_spec(
        safe_name.clone(),
        field,
        constraint,
        None,
        !skip_validation,
        format_cjk.as_ref(),
        use_text_field,
    );
    let schema = SchemaDoc::new(
        format.id.clone(),
        Endian::Little,
        BodySpec::SparseFields { fields: vec![spec] },
    );
    let edit = FieldEdit::new(safe_name, schema_val);
    let hooks = WsSaveHooks::new();
    let patched =
        formatkit_schema::patch(&schema, bytes, &[edit], &hooks).map_err(CoreError::from)?;
    bytes.copy_from_slice(&patched);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_index_wraps_at_byte_width_even_at_host_limit() {
        let params = BTreeMap::from([("index_base".to_owned(), usize::MAX.to_string())]);
        let input = [0, 0, 1, 2, 3];
        let encoded = apply_linear_seed_stream(&input, &params, true).unwrap();
        let reference = BTreeMap::from([("index_base".to_owned(), "255".to_owned())]);
        assert_eq!(
            encoded,
            apply_linear_seed_stream(&input, &reference, true).unwrap()
        );
        assert_eq!(
            apply_linear_seed_stream(&encoded, &params, false).unwrap(),
            input
        );
    }

    use formatkit_core::Endian;
    use formatkit_schema::{GuardSpec, ScalarWidth};
    use serde_json::json;

    #[test]
    fn p1_2_fix_with_context_rejects_non_blank_save_with_failing_inner_guard() {
        let def = json!({
            "schema": "swankit-save-def/2",
            "id": "synthetic.p1_2_inner_guard",
            "implementation": "schema",
            "media": [{ "kind": "cartridge-eeprom", "sizes": [16] }],
            "primitives": {},
            "checksums": {},
            "validity": {},
            "blocks": [],
            "records": [],
            "fields": [
                { "name": "tag", "offset": 0, "medium": "cartridge-eeprom", "size": 2, "encoding": "u16le", "type": "unsigned" },
                { "name": "score", "offset": 4, "medium": "cartridge-eeprom", "size": 2, "encoding": "u16le", "type": "unsigned" }
            ],
            "schema_rules": {
                "repair_supported": true,
                "outer_guards": [{ "kind": "exact_size", "bytes": 16 }],
                "inner_guards": [{ "kind": "magic", "offset": 0, "bytes": [0x53, 0x56] }]
            }
        });
        let fmt = Format::from_json(&def.to_string()).expect("parse synthetic format");
        let ctx = DecodeContext::default();

        // Non-blank image with valid outer guard (size == 16) but failing inner guard (wrong magic).
        let mut invalid = vec![0x11u8; 16];
        assert!(
            fmt.fix_with_context(&mut invalid, "bad.eep", &ctx).is_err(),
            "fix_with_context must reject non-blank save whose inner guard fails"
        );

        // Non-blank image with matching inner guard succeeds as a valid checksum-free no-op.
        let mut valid = vec![0x11u8; 16];
        valid[0] = 0x53;
        valid[1] = 0x56;
        assert!(fmt.fix_with_context(&mut valid, "ok.eep", &ctx).is_ok());
    }

    #[test]
    fn p1_3_guard_matches_bytes_supports_u24_and_schema_endian() {
        let le_bytes = [0x34, 0x12, 0xAB, 0x00];
        let be_bytes = [0xAB, 0x12, 0x34, 0x00];
        let hooks = WsSaveHooks::new();
        let verify_guard = |guard: GuardSpec, endian: Endian, raw: &[u8]| {
            let mut schema = SchemaDoc::new(
                "synthetic.guard_test",
                endian,
                BodySpec::SparseFields { fields: Vec::new() },
            );
            schema.outer_guards.push(guard);
            formatkit_schema::verify(&schema, raw, &hooks).outer_guards_ok
        };

        let guard_default_endian = GuardSpec::Version {
            offset: 0,
            width: ScalarWidth::U24,
            endian: None,
            allowed: vec![0x00AB_1234],
        };
        assert!(verify_guard(
            guard_default_endian.clone(),
            Endian::Little,
            &le_bytes
        ));
        assert!(!verify_guard(
            guard_default_endian.clone(),
            Endian::Little,
            &be_bytes
        ));
        assert!(verify_guard(
            guard_default_endian.clone(),
            Endian::Big,
            &be_bytes
        ));
        assert!(!verify_guard(guard_default_endian, Endian::Big, &le_bytes));

        let guard_explicit_be = GuardSpec::Version {
            offset: 0,
            width: ScalarWidth::U24,
            endian: Some(Endian::Big),
            allowed: vec![0x00AB_1234],
        };
        assert!(verify_guard(guard_explicit_be, Endian::Little, &be_bytes));
    }

    #[test]
    fn p1_3_patch_via_schema_activates_blank_slot_and_resigns_checksum() {
        // Two 8-byte slots: bytes [0..6] data + [6..8] u16 sum checksum; slot 1 at [8..16].
        // Also wrap the whole buffer in a reversible XOR transform (0x5A) so we exercise
        // forward transform evaluation in filter_schema_for_bytes too!
        let def = json!({
            "schema": "swankit-save-def/2",
            "id": "synthetic.p1_3_two_slot_xor",
            "implementation": "schema",
            "media": [{ "kind": "cartridge-eeprom", "sizes": [16] }],
            "primitives": {},
            "checksums": {},
            "validity": {},
            "blocks": [],
            "records": [],
            "fields": [
                { "name": "slot0_hp", "offset": 0, "medium": "cartridge-eeprom", "size": 2, "encoding": "u16le", "type": "unsigned" },
                { "name": "slot1_hp", "offset": 8, "medium": "cartridge-eeprom", "size": 2, "encoding": "u16le", "type": "unsigned" }
            ],
            "schema_rules": {
                "transforms": [
                    { "kind": "xor_key_mask", "offset": 0, "length": 16, "key": [90] }
                ],
                "checksums": [
                    {
                        "name": "slot0",
                        "algorithm": { "kind": "sum16" },
                        "covered_ranges": [{ "start": 0, "end": 6 }],
                        "stored_offset": 6,
                        "stored_width": 2
                    },
                    {
                        "name": "slot1",
                        "algorithm": { "kind": "sum16" },
                        "covered_ranges": [{ "start": 8, "end": 14 }],
                        "stored_offset": 14,
                        "stored_width": 2
                    }
                ],
                "slot_non_blank": {
                    "slot0": { "start": 0, "end": 8 },
                    "slot1": { "start": 8, "end": 16 }
                }
            }
        });
        let fmt = Format::from_json(&def.to_string()).expect("parse synthetic format");
        let ctx = DecodeContext::default();

        // Build logical image: slot 0 active (hp=100, valid checksum=100), slot 1 blank (all 0x00).
        let mut logical = [0u8; 16];
        logical[0..2].copy_from_slice(&100u16.to_le_bytes());
        logical[6..8].copy_from_slice(&100u16.to_le_bytes());
        // Encrypt with XOR 0x5A.
        let raw: Vec<u8> = logical.iter().map(|&b| b ^ 0x5A).collect();

        // Initially only slot0 is active and valid.
        let rep0 = verify_via_schema(&fmt, &raw, &ctx).expect("verify initial");
        assert!(rep0.ok, "initial verify failed: {:?}", rep0.issues);
        assert_eq!(rep0.checksums.len(), 1);
        assert_eq!(rep0.checksums[0].name, "slot0");

        // Patch slot1_hp = 250, activating previously-blank slot 1!
        let patched = patch_via_schema(
            &fmt,
            &raw,
            &[FieldEdit::new("slot1_hp", SchemaValue::UInt(250))],
            &ctx,
        )
        .expect("patch activating slot 1");

        // Both slot0 and newly-activated slot1 must now be active and pass verification!
        let rep1 = verify_via_schema(&fmt, &patched, &ctx).expect("verify post-patch");
        assert!(rep1.ok, "post-patch verify failed: {:?}", rep1.issues);
        assert_eq!(rep1.checksums.len(), 2);
        assert!(rep1.checksums.iter().all(|c| c.ok));
    }

    #[test]
    fn p1_4_ws_non_blank_accepts_u16_0x00ff_surrounded_by_ff_and_rejects_blank() {
        let def = json!({
            "schema": "swankit-save-def/2",
            "id": "synthetic.p1_4_u16_00ff",
            "implementation": "schema",
            "media": [{ "kind": "cartridge-eeprom", "sizes": [8] }],
            "primitives": {},
            "checksums": {},
            "validity": {},
            "blocks": [],
            "records": [],
            "fields": [
                { "name": "val", "offset": 0, "medium": "cartridge-eeprom", "size": 2, "encoding": "u16le", "type": "unsigned" }
            ],
            "schema_rules": {
                "validator_hook": "ws_non_blank"
            }
        });
        let fmt = Format::from_json(&def.to_string()).expect("parse synthetic format");
        let ctx = DecodeContext::default();

        // Valid save: u16 = 0x00FF (bytes [0xFF, 0x00]) surrounded by 0xFF bytes.
        let mut valid = [0xFFu8; 8];
        valid[0..2].copy_from_slice(&0x00FFu16.to_le_bytes());
        let rep_valid = verify_via_schema(&fmt, &valid, &ctx).expect("verify valid");
        assert!(
            rep_valid.ok,
            "u16 = 0x00FF surrounded by 0xFF must NOT be rejected as blank: {:?}",
            rep_valid.issues
        );

        // Blank all-0xFF save must be rejected.
        let blank_ff = [0xFFu8; 8];
        let rep_ff = verify_via_schema(&fmt, &blank_ff, &ctx).expect("verify all-ff");
        assert!(!rep_ff.ok, "all-0xFF save must be rejected");

        // Blank all-0x00 save must be rejected.
        let blank_00 = [0x00u8; 8];
        let rep_00 = verify_via_schema(&fmt, &blank_00, &ctx).expect("verify all-00");
        assert!(!rep_00.ok, "all-0x00 save must be rejected");
    }

    #[test]
    fn crc16_msb_shift_inv_matches_bit_shift_oracle_for_all_lengths() {
        fn oracle(poly: u16, mut crc: u16, data: &[u8]) -> u16 {
            for &b in data {
                let mut c = b;
                for _ in 0..8 {
                    let bit = u16::from((c & 0x80) != 0);
                    c <<= 1;
                    let top = (crc & 0x8000) != 0;
                    crc = (crc << 1) | bit;
                    if top {
                        crc ^= poly;
                    }
                }
            }
            !crc
        }

        let payload: Vec<u8> = (0..64u8)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        for (poly, seed) in [(0x1021u16, 0xFFFFu16), (0x8005, 0x0000), (0x1234, 0xCAFE)] {
            for len in 0..=payload.len() {
                assert_eq!(
                    ws_crc16_msb_shift_inv(poly, seed, &payload[..len]),
                    oracle(poly, seed, &payload[..len]),
                    "mismatch for poly={poly:#06x}, seed={seed:#06x}, len={len}"
                );
            }
        }
    }
}
