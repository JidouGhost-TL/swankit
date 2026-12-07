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

use crate::value::bad;
use crate::{Constraint, DecodeContext, Field, Format};
use formatkit_core::{bytes_at, DigestProvider, Endian, Error as CoreError, Result};
use formatkit_layout::{Charmap, CharmapEntry, RuntimeFixedRecords};
use formatkit_schema::{
    BodySpec, Bounds, ByteRange, ChecksumAlgorithm, ChecksumSpec, CountSpec, CoverageMode,
    DecodedDoc, FieldEdit, FieldSpec, FieldType, FieldUiMeta, GuardSpec, SchemaDoc, SchemaError,
    SchemaHooks, SchemaMetadata, SlotSpec, TextEncoding, TextErrorPolicy, Value as SchemaValue,
    VerificationReport, SCHEMA_VERSION_1,
};
use serde_json::Value as Json;
use sha1::Digest as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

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

/// Static 43-code charmap matching `ws_save::OwnerProfile` name encoding.
#[must_use]
pub fn owner_charmap() -> &'static Charmap {
    static OWNER_CHARMAP: OnceLock<Charmap> = OnceLock::new();
    OWNER_CHARMAP.get_or_init(|| {
        let mut entries = Vec::with_capacity(43);
        entries.push(CharmapEntry::new(vec![0], " "));
        for code in 1u8..=10 {
            let ch = char::from(b'0' + code - 1);
            entries.push(CharmapEntry::new(vec![code], ch.to_string()));
        }
        for code in 11u8..=36 {
            let ch = char::from(b'A' + code - 11);
            entries.push(CharmapEntry::new(vec![code], ch.to_string()));
        }
        entries.push(CharmapEntry::new(vec![37], "♥"));
        entries.push(CharmapEntry::new(vec![38], "♪"));
        entries.push(CharmapEntry::new(vec![39], "+"));
        entries.push(CharmapEntry::new(vec![40], "-"));
        entries.push(CharmapEntry::new(vec![41], "?"));
        entries.push(CharmapEntry::new(vec![42], "."));
        Charmap::new(entries, Vec::new()).expect("static owner charmap is valid")
    })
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
    Err(format!("checksum parameter `{key}` must be an unsigned integer"))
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
            "ws_rotate_sum_right" | "rotate_sum_right" => {
                ws_save::checksum::rotate_sum_right(data)
                    .map(u64::from)
                    .map_err(|e| SchemaError::HookFailed {
                        kind: "checksum",
                        name: name.to_owned(),
                        detail: e.to_string(),
                    })
            }
            "ws_fold"
            | "fold"
            | "ws_weighted_offset"
            | "weighted_offset"
            | "ws_rotate_then_sum"
            | "rotate_then_sum"
            | "ws_sum_then_rotate"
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

fn canonical_field_names(fields: &[Field]) -> Vec<String> {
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
    /// Remaining definitions (inline AST checksums, custom ciphers, ROM tables, or carriers).
    Legacy,
}

impl MigrationTier {
    /// Return `true` for Phase 2 migrated tiers (`Tier1ChecksumBound`, `Tier2CopyGroup`, `Tier3CjkText`).
    #[must_use]
    pub const fn is_phase2_migrated(self) -> bool {
        matches!(
            self,
            Self::Tier1ChecksumBound | Self::Tier2CopyGroup | Self::Tier3CjkText
        )
    }
}

fn json_detect_cjk_encoding(val: &Json) -> Option<TextEncoding> {
    match val {
        Json::String(s) => {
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
        Json::Array(items) => items.iter().find_map(json_detect_cjk_encoding),
        Json::Object(map) => map.values().find_map(json_detect_cjk_encoding),
        _ => None,
    }
}

/// Detect the primary Japanese text encoding declared by a save definition's program, if any.
#[must_use]
pub fn detect_cjk_encoding(format: &Format) -> Option<TextEncoding> {
    json_detect_cjk_encoding(&format.definition()["program"])
}

/// Classify `format` into its structural migration tier.
#[must_use]
pub fn migration_tier(format: &Format) -> MigrationTier {
    if format.fields.is_empty() {
        return MigrationTier::Legacy;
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
    MigrationTier::Legacy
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

fn field_matches_image_len(format: &Format, field: &Field, image_len: usize) -> bool {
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
        (false, true) => !is_internal_eeprom_medium(&field.medium),
        _ => true,
    }
}

fn translate_definition(format: &Format, filter_len: Option<usize>) -> Result<SchemaDoc> {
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
    let mut tags = Vec::new();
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

    if let Some(ref cjk) = format_cjk {
        let label = match cjk {
            TextEncoding::ShiftJis => "shift_jis",
            TextEncoding::Cp932 => "cp932",
            TextEncoding::EucJp => "euc_jp",
            _ => "cjk",
        };
        tags.push(format!("cjk:{label}"));
    }

    let mut outer_guards = Vec::new();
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

    Ok(SchemaDoc {
        schema_version: SCHEMA_VERSION_1.into(),
        id: format.id.clone(),
        endian: Endian::Little,
        coverage: CoverageMode::Sparse,
        outer_guards,
        transforms: Vec::new(),
        inner_guards: Vec::new(),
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
            validator_hook: None,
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
pub fn read_record_slice(
    bytes: &[u8],
    start: usize,
    width: usize,
    index: usize,
) -> Result<&[u8]> {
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
    let table = RuntimeFixedRecords::new(region, width)
        .map_err(|e| CoreError::Malformed(e.to_string()))?;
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

/// Verify `bytes` against the schema translated from `format` (filtered to `bytes.len()`).
pub fn verify_via_schema(
    format: &Format,
    bytes: &[u8],
    context: &DecodeContext,
) -> Result<VerificationReport> {
    let schema = def_to_schema_doc_for_len(format, bytes.len())?;
    let hooks = WsSaveHooks::with_context(context);
    Ok(formatkit_schema::verify(&schema, bytes, &hooks))
}

/// Decode `bytes` via `formatkit-schema` using the schema translated from `format`.
pub fn decode_via_schema(
    format: &Format,
    bytes: &[u8],
    context: &DecodeContext,
) -> Result<DecodedDoc> {
    let schema = def_to_schema_doc_for_len(format, bytes.len())?;
    let hooks = WsSaveHooks::with_context(context);
    formatkit_schema::decode(&schema, bytes, &hooks).map_err(CoreError::from)
}

/// Patch `bytes` via `formatkit-schema` using the schema translated from `format`
/// (including `CopyGroup` mirror synchronization, constraint checks, checksum re-signing,
/// and untouched-byte conservation).
pub fn patch_via_schema(
    format: &Format,
    bytes: &[u8],
    edits: &[FieldEdit],
    context: &DecodeContext,
) -> Result<Vec<u8>> {
    let schema = def_to_schema_doc_for_len(format, bytes.len())?;
    let hooks = WsSaveHooks::with_context(context);
    formatkit_schema::patch(&schema, bytes, edits, &hooks).map_err(CoreError::from)
}

/// Repair `bytes` via the schema-backed execution path: re-signs declarative
/// [`ChecksumSpec`]s (honoring [`ChecksumSpec::condition`] so inactive slots are
/// untouched) via `formatkit_schema::patch`, and falls back to the definition's
/// documented repair routine when inline program checksums are present.
pub fn repair_via_schema(
    format: &Format,
    bytes: &mut [u8],
    name: &str,
    context: &DecodeContext,
) -> Result<()> {
    let schema = def_to_schema_doc_for_len(format, bytes.len())?;
    if !schema.checksums.is_empty() {
        let hooks = WsSaveHooks::with_context(context);
        let patched =
            formatkit_schema::patch(&schema, bytes, &[], &hooks).map_err(CoreError::from)?;
        if patched.len() != bytes.len() {
            return Err(bad("repair changes image size"));
        }
        bytes.copy_from_slice(&patched);
        return Ok(());
    }
    format.fix_with_context(bytes, name, context)
}

fn parse_packed_bcd_json(
    value: &Json,
    field_size: usize,
    digits: u8,
    byte_order: &str,
    minimum: u64,
    maximum: u64,
) -> Result<u64> {
    let numeric = if let Some(n) = value.as_u64() {
        let cap = 10u64
            .checked_pow(u32::from(digits))
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(|| bad("packed BCD digit extent"))?;
        if n > cap {
            return Err(bad("packed BCD value exceeds declared digits"));
        }
        n
    } else {
        let input = value
            .as_array()
            .ok_or_else(|| bad("packed BCD field requires byte array"))?;
        if input.len() != field_size {
            return Err(bad("field edit extent"));
        }
        let mut bytes = input
            .iter()
            .map(|v| {
                v.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| bad("byte edit range"))
            })
            .collect::<Result<Vec<_>>>()?;
        if byte_order == "little" {
            bytes.reverse();
        }
        let padding = bytes
            .len()
            .checked_mul(2)
            .and_then(|n| n.checked_sub(usize::from(digits)))
            .ok_or_else(|| bad("packed BCD digit extent"))?;
        let mut acc = 0u64;
        for (index, byte) in bytes.into_iter().enumerate() {
            for (within_byte, digit) in [byte >> 4, byte & 0x0f].into_iter().enumerate() {
                let nibble = index * 2 + within_byte;
                if nibble < padding {
                    if digit != 0 {
                        return Err(bad("nonzero packed BCD padding digit"));
                    }
                } else {
                    if digit > 9 {
                        return Err(bad("invalid packed BCD digit"));
                    }
                    acc = acc
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(u64::from(digit)))
                        .ok_or_else(|| bad("packed BCD value overflow"))?;
                }
            }
        }
        acc
    };
    if numeric < minimum || numeric > maximum {
        return Err(bad(format!(
            "packed BCD value {numeric} is outside field constraint {minimum}..={maximum}"
        )));
    }
    Ok(numeric)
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
