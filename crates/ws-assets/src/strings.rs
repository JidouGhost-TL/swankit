//! Record-level multi-string text export and replacement (`swankit.strings/1`).
//!
//! Splits NUL-delimited (`0x00`) text assets into indexed string records with
//! exact decoded offsets, ROM offsets (when uncompressed), slot byte budgets,
//! and trailing NUL counts. Supports three replacement modes:
//!
//! - `in-place` (default): patches only the specified record indices, hard-fails
//!   if any edited record exceeds its `max_bytes`, auto-pads shorter records to
//!   exact slot width (`nul` or `space`), and preserves untouched records
//!   bit-for-bit.
//! - `sequential`: reassembles all records back-to-back with their original NUL
//!   separators (no per-record `max_bytes` cap) and delegates placement and
//!   whole-asset relocation to the standard replacement pipeline.
//! - `repack`: packs variable-length records back-to-back with single NUL
//!   terminators, delegates placement/relocation, and optionally rewrites a
//!   declared `pointer_table` with each record's final offset relative to the
//!   placed bank base.
use crate::data::decode_asset_with_framing;
use crate::map::{Asset, AssetMap, Codec, Endian, Kind, Num, Signed};
use crate::script_sjis::{
    decode_script_sjis_record, encode_script_sjis, is_script_sjis, params_for_asset,
};
use crate::text::{Charmaps, MAX_TEXT_BYTES};
use crate::{check_identity, malformed};
use formatkit_core::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ws_text::TextLimits;

/// Schema identifier for record-level multi-string documents.
pub const STRINGS_SCHEMA: &str = "swankit.strings/1";

/// Replacement strategy for a [`StringsDocument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StringsMode {
    /// Patch records in place, enforcing `max_bytes` and preserving every
    /// `<0x00>` record boundary offset.
    #[default]
    InPlace,
    /// Reassemble all records back-to-back with their original NUL separators
    /// (no per-record `max_bytes` cap), relocating the bank if needed.
    Sequential,
    /// Pack variable-length records back-to-back and optionally rewrite a
    /// declared `pointer_table` relative to the placed bank base.
    Repack,
}

/// Padding byte used when an edited record is shorter than its slot in
/// `in-place` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StringsPad {
    /// NUL (`0x00`) padding (default).
    #[default]
    Nul,
    /// ASCII space (`0x20`) padding.
    Space,
}

impl StringsPad {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Nul => 0x00,
            Self::Space => 0x20,
        }
    }
}

fn default_pointer_width() -> u8 {
    2
}

/// Optional ROM pointer table rewritten after `repack` placement/relocation.
///
/// For record `i` placed at ROM offset `target = placed_offset + prefix + record_offset[i]`,
/// the stored entry value is `target - base`, encoded as `width` bytes in `endian` order
/// at `offset + i * stride + pointer_offset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StringsPointerTable {
    /// ROM file offset of the first pointer table entry.
    pub offset: Num,
    /// Byte width of each pointer entry (`1..=8`, default `2`).
    #[serde(default = "default_pointer_width")]
    pub width: u8,
    /// Byte order of each pointer entry (`little` default, or `big`).
    #[serde(default)]
    pub endian: Endian,
    /// Base subtracted from each record's final ROM offset (default `0`).
    #[serde(default)]
    pub base: Signed,
    /// Optional byte stride between consecutive entries (defaults to `width`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stride: Option<Num>,
    /// Optional byte offset of the pointer inside each strided entry (default `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_offset: Option<Num>,
}

/// One NUL-delimited string record inside a text asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StringRecord {
    /// Zero-based record index within the text asset.
    pub index: usize,
    /// Byte offset of the record within the decoded payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Hexadecimal ROM file offset of the record (present when uncompressed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_offset: Option<String>,
    /// Maximum encoded content bytes that fit in place without moving the next record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    /// Number of trailing `0x00` bytes following this record's content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nul_count: Option<usize>,
    /// Optional per-record padding override for `in-place` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad: Option<StringsPad>,
    /// Original decoded string (informational on import).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig: Option<String>,
    /// Editable string content.
    pub text: String,
}

/// Exported or edited `swankit.strings/1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StringsDocument {
    /// Schema identifier: must be `"swankit.strings/1"`.
    pub schema: String,
    /// Target asset ID in the asset map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    /// Replacement mode (`"in-place"`, `"sequential"`, or `"repack"`).
    #[serde(default)]
    pub mode: StringsMode,
    /// Default padding byte for shorter `in-place` records (`"nul"` or `"space"`).
    #[serde(default)]
    pub pad: StringsPad,
    /// Optional 1- or 2-byte hexadecimal record terminator (e.g. `"ff"`, `"ffff"`).
    /// Defaults to `"00"` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminator: Option<String>,
    /// Optional pointer table rewritten in `"repack"` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_table: Option<StringsPointerTable>,
    /// Full or partial list of string records matched by `index`.
    pub records: Vec<StringRecord>,
}

/// Internal parsed slice of one original record in a decoded payload.
#[derive(Debug, Clone)]
struct RawRecord {
    start: usize,
    content_end: usize,
    slot_end: usize,
    term_count: usize,
    max_bytes: usize,
}

/// Parse a 1- or 2-byte hexadecimal record terminator (optional `0x` prefix).
pub fn parse_terminator_hex(s: &str) -> Result<Vec<u8>> {
    let trimmed = s.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() {
        return Err(malformed(format!(
            "invalid terminator {s:?}: expected 1- or 2-byte hexadecimal value (e.g. \"00\", \"ff\", \"ffff\")"
        )));
    }
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(malformed(format!(
            "invalid terminator {s:?}: must contain only hexadecimal digits"
        )));
    }
    if !hex.len().is_multiple_of(2) {
        return Err(malformed(format!(
            "invalid terminator {s:?}: expected an even number of hex digits (2 or 4, got {})",
            hex.len()
        )));
    }
    let byte_len = hex.len() / 2;
    if !(1..=2).contains(&byte_len) {
        return Err(malformed(format!(
            "invalid terminator {s:?}: must be 1 or 2 bytes (got {byte_len} bytes)"
        )));
    }
    let mut out = Vec::with_capacity(byte_len);
    for pair in hex.as_bytes().chunks_exact(2) {
        let pair_str = std::str::from_utf8(pair).map_err(|_| malformed("invalid hex utf8"))?;
        let byte = u8::from_str_radix(pair_str, 16)
            .map_err(|e| malformed(format!("invalid terminator byte {pair_str:?}: {e}")))?;
        out.push(byte);
    }
    Ok(out)
}

fn validate_terminator(terminator: &[u8]) -> Result<()> {
    if !(1..=2).contains(&terminator.len()) {
        return Err(malformed(format!(
            "invalid terminator length {}: must be 1 or 2 bytes",
            terminator.len()
        )));
    }
    Ok(())
}

fn format_terminator_hex(terminator: &[u8]) -> String {
    let mut s = String::with_capacity(terminator.len() * 2);
    for &b in terminator {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn fill_repeating(buf: &mut Vec<u8>, target_len: usize, pattern: &[u8]) {
    if buf.len() >= target_len || pattern.is_empty() {
        return;
    }
    let rem = target_len - buf.len();
    for i in 0..rem {
        buf.push(pattern[i % pattern.len()]);
    }
}

/// Result of applying a [`StringsDocument`] to an asset's decoded payload.
#[derive(Debug, Clone)]
pub(crate) struct PatchedStrings {
    pub payload: Vec<u8>,
    pub record_offsets: Vec<usize>,
    pub pointer_table: Option<StringsPointerTable>,
}

/// Whether a JSON value declares `"schema": "swankit.strings/1"`.
pub fn is_strings_document(value: &serde_json::Value) -> bool {
    value.get("schema").and_then(serde_json::Value::as_str) == Some(STRINGS_SCHEMA)
}

/// Parse and validate a `swankit.strings/1` JSON document.
pub fn parse_strings_document(value: &serde_json::Value) -> Result<StringsDocument> {
    let doc: StringsDocument = serde_json::from_value(value.clone())
        .map_err(|e| malformed(format!("invalid {STRINGS_SCHEMA} document: {e}")))?;
    if doc.schema != STRINGS_SCHEMA {
        return Err(malformed(format!(
            "unsupported strings schema {:?}; expected {STRINGS_SCHEMA:?}",
            doc.schema
        )));
    }
    if let Some(term) = &doc.terminator {
        parse_terminator_hex(term)?;
    }
    Ok(doc)
}

fn split_records(decoded: &[u8], terminator: &[u8]) -> Vec<RawRecord> {
    let tlen = terminator.len();
    debug_assert!((1..=2).contains(&tlen));
    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos < decoded.len() {
        let start = pos;
        while pos < decoded.len() && !decoded[pos..].starts_with(terminator) {
            pos += 1;
        }
        let content_end = pos;
        let mut term_count = 0usize;
        while decoded[pos..].starts_with(terminator) {
            pos += tlen;
            term_count += 1;
        }
        let content_len = content_end - start;
        let max_bytes = if term_count > 0 {
            content_len + (term_count - 1) * tlen
        } else {
            content_len
        };
        records.push(RawRecord {
            start,
            content_end,
            slot_end: pos,
            term_count,
            max_bytes,
        });
    }
    records
}

fn text_limits() -> TextLimits {
    TextLimits {
        input_bytes: MAX_TEXT_BYTES,
        ..TextLimits::default()
    }
}

/// Text decoding strategy selected for `assets strings` and `.strings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringsCodec {
    Charmap,
    ScriptSjis,
    Ascii,
}

fn resolve_strings_codec(asset: &Asset) -> Option<StringsCodec> {
    if asset.kind == Kind::Text {
        if is_script_sjis(asset) {
            return Some(StringsCodec::ScriptSjis);
        }
        if asset.relations.charmap.is_some() {
            return Some(StringsCodec::Charmap);
        }
        return match asset.format_id.as_deref() {
            Some("ws.text.shift-jis" | "ws.text.script-sjis") => Some(StringsCodec::ScriptSjis),
            Some("ws.text.ascii") => Some(StringsCodec::Ascii),
            _ => Some(StringsCodec::Charmap),
        };
    }
    if matches!(asset.kind, Kind::DataTable | Kind::Other) {
        if let Some(fid) = asset.format_id.as_deref() {
            if fid.starts_with("ws.text.") {
                return match fid {
                    "ws.text.shift-jis" | "ws.text.script-sjis" => Some(StringsCodec::ScriptSjis),
                    "ws.text.ascii" => Some(StringsCodec::Ascii),
                    _ if asset.relations.charmap.is_some() => Some(StringsCodec::Charmap),
                    _ => Some(StringsCodec::ScriptSjis),
                };
            }
        }
    }
    None
}

/// Whether `asset` can be exported via `assets strings` and patched via
/// `swankit.strings/1` documents.
pub(crate) fn supports_strings_asset(asset: &Asset) -> bool {
    resolve_strings_codec(asset).is_some()
}

fn looks_like_hex_token(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && bytes[0] == b'<'
        && bytes[1] == b'0'
        && matches!(bytes[2], b'x' | b'X')
        && bytes[3].is_ascii_hexdigit()
        && bytes[4].is_ascii_hexdigit()
        && bytes[5] == b'>'
}

fn decode_ascii_record(content: &[u8]) -> String {
    let mut out = String::with_capacity(content.len());
    for (i, &b) in content.iter().enumerate() {
        if (0x20..=0x7E).contains(&b) && !(b == b'<' && looks_like_hex_token(&content[i..])) {
            out.push(b as char);
        } else {
            out.push_str(&format!("<0x{b:02X}>"));
        }
    }
    out
}

fn encode_ascii_record(asset_id: &str, text: &str) -> Result<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' && looks_like_hex_token(&bytes[i..]) {
            let hex = std::str::from_utf8(&bytes[i + 3..i + 5])
                .map_err(|_| malformed(format!("{asset_id}: invalid hex escape")))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| malformed(format!("{asset_id}: invalid hex escape <0x{hex}>")))?;
            out.push(val);
            i += 6;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_ascii() {
            out.push(ch as u8);
            i += 1;
        } else {
            return Err(malformed(format!(
                "{asset_id}: non-ASCII character {ch:?} in ws.text.ascii record"
            )));
        }
    }
    Ok(out)
}

fn decode_record(
    asset: &Asset,
    charmaps: &Charmaps,
    codec: StringsCodec,
    content: &[u8],
) -> Result<String> {
    if content.is_empty() {
        return Ok(String::new());
    }
    match codec {
        StringsCodec::ScriptSjis => {
            let decoded = decode_script_sjis_record(content, &params_for_asset(asset))
                .map_err(|e| malformed(format!("{}: {e}", asset.id)))?;
            Ok(decoded.text)
        }
        StringsCodec::Ascii => Ok(decode_ascii_record(content)),
        StringsCodec::Charmap => {
            let charmap = charmaps.for_asset(asset)?;
            let decoded = charmap.decode(content, text_limits())?;
            if decoded.consumed != content.len() {
                return Err(malformed(format!(
                    "{}: text record stopped at byte {} of {}",
                    asset.id,
                    decoded.consumed,
                    content.len()
                )));
            }
            Ok(decoded.text)
        }
    }
}

fn encode_record(
    asset: &Asset,
    charmaps: &Charmaps,
    codec: StringsCodec,
    orig_content: &[u8],
    text: &str,
    terminator: &[u8],
) -> Result<Vec<u8>> {
    match codec {
        StringsCodec::ScriptSjis => encode_script_sjis(text, &params_for_asset(asset))
            .map_err(|e| malformed(format!("{}: {e}", asset.id))),
        StringsCodec::Ascii => encode_ascii_record(&asset.id, text),
        StringsCodec::Charmap => {
            let charmap = charmaps.for_asset(asset)?;
            let limits = text_limits();
            let mut encoded =
                if !orig_content.is_empty() && charmap.decode(orig_content, limits).is_ok() {
                    charmap
                        .encode_edit(orig_content, text, limits)
                        .map_err(|e| malformed(format!("{}: {e}", asset.id)))?
                } else {
                    charmap
                        .encode(text, MAX_TEXT_BYTES)
                        .map_err(|e| malformed(format!("{}: {e}", asset.id)))?
                };
            // `CharacterMap::encode` appends an invisible end control when the
            // charmap defines one. Strip that trailing terminator because
            // record boundaries manage their own terminators.
            if encoded.ends_with(terminator) {
                let without_term = &encoded[..encoded.len() - terminator.len()];
                if without_term.is_empty() && text.is_empty() {
                    encoded.truncate(without_term.len());
                } else if let Ok(check) = charmap.decode(without_term, limits) {
                    if check.text == text && check.consumed == without_term.len() {
                        encoded.truncate(without_term.len());
                    }
                }
            }
            Ok(encoded)
        }
    }
}

/// Export all NUL-delimited (`0x00`) string records of a text asset using
/// builtin or inline character maps.
pub fn export_strings(rom: &[u8], map: &AssetMap, id: &str) -> Result<StringsDocument> {
    let charmaps = Charmaps::load(map, |name| {
        Err(malformed(format!(
            "charmap file {name:?} requires export_strings_with"
        )))
    })?;
    export_strings_with(rom, map, &charmaps, id)
}

/// Export all NUL-delimited (`0x00`) string records of a text asset with
/// pre-loaded character maps.
pub fn export_strings_with(
    rom: &[u8],
    map: &AssetMap,
    charmaps: &Charmaps,
    id: &str,
) -> Result<StringsDocument> {
    export_strings_with_terminator(rom, map, charmaps, id, &[0x00])
}

/// Export all string records of a text asset delimited by a 1- or 2-byte
/// `terminator` sequence with pre-loaded character maps.
pub fn export_strings_with_terminator(
    rom: &[u8],
    map: &AssetMap,
    charmaps: &Charmaps,
    id: &str,
    terminator: &[u8],
) -> Result<StringsDocument> {
    validate_terminator(terminator)?;
    check_identity(map, rom)?;
    let asset = map.asset(id)?;
    let codec = resolve_strings_codec(asset).ok_or_else(|| {
        malformed(format!(
            "{id}: assets strings requires a text asset (got {})",
            asset.kind.name()
        ))
    })?;
    let (stored, framing) = decode_asset_with_framing(map, charmaps, rom, id)?;
    let payload_prefix = framing.codec_header.len() + framing.format_header.len();
    let raw_records = split_records(&stored.decoded, terminator);
    let mut records = Vec::with_capacity(raw_records.len());
    for (index, raw) in raw_records.iter().enumerate() {
        let content = &stored.decoded[raw.start..raw.content_end];
        let text = decode_record(asset, charmaps, codec, content).map_err(|e| {
            malformed(format!(
                "{id}: record {index} at payload offset {:#x}: {e}",
                raw.start
            ))
        })?;
        let rom_offset = (asset.codec == Codec::Raw)
            .then(|| format!("0x{:x}", stored.offset + payload_prefix + raw.start));
        records.push(StringRecord {
            index,
            offset: Some(raw.start),
            rom_offset,
            max_bytes: Some(raw.max_bytes),
            nul_count: Some(raw.term_count),
            pad: None,
            orig: Some(text.clone()),
            text,
        });
    }
    let terminator_field = if terminator == [0x00] {
        None
    } else {
        Some(format_terminator_hex(terminator))
    };
    Ok(StringsDocument {
        schema: STRINGS_SCHEMA.to_owned(),
        asset_id: Some(id.to_owned()),
        mode: StringsMode::InPlace,
        pad: StringsPad::Nul,
        terminator: terminator_field,
        pointer_table: None,
        records,
    })
}

/// Apply a [`StringsDocument`] against the asset's original decoded payload.
pub(crate) fn patch_strings_payload(
    asset: &Asset,
    charmaps: &Charmaps,
    original_decoded: &[u8],
    doc: &StringsDocument,
) -> Result<PatchedStrings> {
    let codec = resolve_strings_codec(asset).ok_or_else(|| {
        malformed(format!(
            "{}: {STRINGS_SCHEMA} input requires a text asset (got {})",
            asset.id,
            asset.kind.name()
        ))
    })?;
    if let Some(doc_id) = doc.asset_id.as_deref().filter(|s| !s.is_empty()) {
        if doc_id != asset.id {
            return Err(malformed(format!(
                "{}: {STRINGS_SCHEMA} asset_id {doc_id:?} does not match target asset {:?}",
                asset.id, asset.id
            )));
        }
    }
    if doc.pointer_table.is_some() && doc.mode != StringsMode::Repack {
        return Err(malformed(format!(
            "{}: pointer_table is only supported with mode \"repack\"",
            asset.id
        )));
    }
    if let Some(pt) = &doc.pointer_table {
        if asset.codec != Codec::Raw {
            return Err(malformed(format!(
                "{}: repack with pointer_table requires a raw (uncompressed) text asset",
                asset.id
            )));
        }
        if !(1..=8).contains(&pt.width) {
            return Err(malformed(format!(
                "{}: pointer_table width must be 1..=8 (got {})",
                asset.id, pt.width
            )));
        }
    }

    let terminator = match doc.terminator.as_deref() {
        Some(hex) => parse_terminator_hex(hex)?,
        None => vec![0x00],
    };
    let orig_records = split_records(original_decoded, &terminator);
    let mut patches: BTreeMap<usize, &StringRecord> = BTreeMap::new();
    for rec in &doc.records {
        if rec.index >= orig_records.len() {
            return Err(malformed(format!(
                "{}: string record index {} out of range (asset has {} records)",
                asset.id,
                rec.index,
                orig_records.len()
            )));
        }
        if patches.insert(rec.index, rec).is_some() {
            return Err(malformed(format!(
                "{}: duplicate string record index {}",
                asset.id, rec.index
            )));
        }
    }

    let mut payload = Vec::with_capacity(original_decoded.len());
    let mut record_offsets = Vec::with_capacity(orig_records.len());

    match doc.mode {
        StringsMode::InPlace => {
            for (i, raw) in orig_records.iter().enumerate() {
                record_offsets.push(payload.len());
                let orig_slot = &original_decoded[raw.start..raw.slot_end];
                let orig_content = &original_decoded[raw.start..raw.content_end];
                let Some(patch) = patches.get(&i) else {
                    payload.extend_from_slice(orig_slot);
                    continue;
                };
                let orig_text = decode_record(asset, charmaps, codec, orig_content)?;
                if patch.text == orig_text && patch.pad.is_none() {
                    payload.extend_from_slice(orig_slot);
                    continue;
                }
                let encoded = encode_record(
                    asset,
                    charmaps,
                    codec,
                    orig_content,
                    &patch.text,
                    &terminator,
                )?;
                if encoded.len() > raw.max_bytes {
                    return Err(malformed(format!(
                        "{}: string record index {} overflow: encoded_bytes={} exceeds max_bytes={}",
                        asset.id,
                        i,
                        encoded.len(),
                        raw.max_bytes
                    )));
                }
                let pad_kind = patch.pad.unwrap_or(doc.pad);
                let pad_len = raw.max_bytes - encoded.len();
                payload.extend_from_slice(&encoded);
                match pad_kind {
                    StringsPad::Space => {
                        payload.resize(payload.len() + pad_len, pad_kind.byte());
                        if raw.term_count > 0 {
                            payload.extend_from_slice(&terminator);
                        }
                    }
                    StringsPad::Nul => {
                        if raw.term_count > 0 {
                            payload.extend_from_slice(&terminator);
                        }
                        let target_len = payload.len() + pad_len;
                        fill_repeating(&mut payload, target_len, &terminator);
                    }
                }
            }
        }
        StringsMode::Sequential => {
            for (i, raw) in orig_records.iter().enumerate() {
                record_offsets.push(payload.len());
                let orig_content = &original_decoded[raw.start..raw.content_end];
                match patches.get(&i) {
                    None => {
                        payload.extend_from_slice(orig_content);
                    }
                    Some(patch) => {
                        let orig_text = decode_record(asset, charmaps, codec, orig_content)?;
                        if patch.text == orig_text {
                            payload.extend_from_slice(orig_content);
                        } else {
                            let encoded = encode_record(
                                asset,
                                charmaps,
                                codec,
                                orig_content,
                                &patch.text,
                                &terminator,
                            )?;
                            payload.extend_from_slice(&encoded);
                        }
                    }
                }
                for _ in 0..raw.term_count {
                    payload.extend_from_slice(&terminator);
                }
            }
            // Fill any reclaimed tail in a raw bank with the terminator sequence
            // so stale bytes from the previous layout do not linger inside the
            // asset's stored range.
            if asset.codec == Codec::Raw && payload.len() < original_decoded.len() {
                fill_repeating(&mut payload, original_decoded.len(), &terminator);
            }
        }
        StringsMode::Repack => {
            for (i, raw) in orig_records.iter().enumerate() {
                record_offsets.push(payload.len());
                let orig_content = &original_decoded[raw.start..raw.content_end];
                match patches.get(&i) {
                    None => {
                        payload.extend_from_slice(orig_content);
                    }
                    Some(patch) => {
                        let orig_text = decode_record(asset, charmaps, codec, orig_content)?;
                        if patch.text == orig_text {
                            payload.extend_from_slice(orig_content);
                        } else {
                            let encoded = encode_record(
                                asset,
                                charmaps,
                                codec,
                                orig_content,
                                &patch.text,
                                &terminator,
                            )?;
                            payload.extend_from_slice(&encoded);
                        }
                    }
                }
                if raw.term_count > 0 {
                    payload.extend_from_slice(&terminator);
                }
            }
            if asset.codec == Codec::Raw && payload.len() < original_decoded.len() {
                fill_repeating(&mut payload, original_decoded.len(), &terminator);
            }
        }
    }

    Ok(PatchedStrings {
        payload,
        record_offsets,
        pointer_table: doc.pointer_table.clone(),
    })
}

/// `(asset_id, start, end)` span written to the ROM buffer.
pub(crate) type WrittenSpan = (String, usize, usize);

/// Rewrite a `pointer_table` declared in a `repack`-mode [`StringsDocument`]
/// after the text bank's final ROM placement (`placed_offset`) is known.
pub(crate) fn rewrite_pointer_table(
    asset_id: &str,
    pt: &StringsPointerTable,
    record_offsets: &[usize],
    placed_offset: usize,
    payload_prefix_len: usize,
    out: &mut [u8],
    footer_start: usize,
) -> Result<(Vec<WrittenSpan>, String)> {
    let table_offset = pt.offset.usize()?;
    let width = usize::from(pt.width);
    if !(1..=8).contains(&width) {
        return Err(malformed(format!(
            "{asset_id}: pointer_table width must be 1..=8 (got {width})"
        )));
    }
    let stride = pt.stride.map_or(Ok(width), Num::usize)?;
    if stride < width {
        return Err(malformed(format!(
            "{asset_id}: pointer_table stride {stride} is smaller than width {width}"
        )));
    }
    let inner = pt.pointer_offset.unwrap_or_default().usize()?;
    if inner.checked_add(width).is_none_or(|e| e > stride) {
        return Err(malformed(format!(
            "{asset_id}: pointer_table pointer_offset ({inner}) + width ({width}) exceeds stride ({stride})"
        )));
    }
    let max_val: u128 = if width == 8 {
        u128::from(u64::MAX)
    } else {
        (1u128 << (8 * width)) - 1
    };

    let mut spans = Vec::with_capacity(record_offsets.len());
    for (i, &rec_offset) in record_offsets.iter().enumerate() {
        let entry_at = i
            .checked_mul(stride)
            .and_then(|n| n.checked_add(table_offset))
            .and_then(|n| n.checked_add(inner))
            .ok_or_else(|| malformed(format!("{asset_id}: pointer_table entry offset overflow")))?;
        let entry_end = entry_at
            .checked_add(width)
            .ok_or_else(|| malformed(format!("{asset_id}: pointer_table entry end overflow")))?;
        if entry_end > out.len() {
            return Err(malformed(format!(
                "{asset_id}: pointer_table entry {i} at {entry_at:#x} exceeds ROM size"
            )));
        }
        if entry_end > footer_start {
            return Err(malformed(format!(
                "{asset_id}: pointer_table entry {i} at {entry_at:#x} overlaps the ROM footer"
            )));
        }
        let target_rom = placed_offset
            .checked_add(payload_prefix_len)
            .and_then(|n| n.checked_add(rec_offset))
            .ok_or_else(|| malformed(format!("{asset_id}: record ROM offset overflow")))?;
        let val_i128 = i128::try_from(target_rom)
            .map_err(|_| malformed(format!("{asset_id}: record ROM offset overflow")))?
            - i128::from(pt.base.0);
        if val_i128 < 0 {
            return Err(malformed(format!(
                "{asset_id}: pointer_table entry {i} target {target_rom:#x} is below base {:#x}",
                pt.base.0
            )));
        }
        let val_u128 = val_i128 as u128;
        if val_u128 > max_val {
            return Err(malformed(format!(
                "{asset_id}: pointer_table entry {i} value {val_u128:#x} overflows {width}-byte pointer"
            )));
        }
        let val = val_u128 as u64;
        let le: Vec<u8> = (0..width).map(|b| (val >> (8 * b)) as u8).collect();
        let bytes: Vec<u8> = match pt.endian {
            Endian::Little => le,
            Endian::Big => le.into_iter().rev().collect(),
        };
        out[entry_at..entry_end].copy_from_slice(&bytes);
        spans.push((asset_id.to_owned(), entry_at, entry_end));
    }

    let action = format!(
        "{asset_id}: rewrote {} pointer_table entries at {table_offset:#x} (placed {placed_offset:#x}, base {:#x})",
        record_offsets.len(),
        pt.base.0
    );
    Ok((spans, action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::{
        Anchor, Asset, CharmapSource, Confidence, Evidence, Format, FreeRange, Reference,
        Relations, RomIdentity, SCHEMA,
    };
    use crate::replace::{
        fix_checksum, replace, replace_batch_with, BatchReplacement, ReplaceInput, ReplaceOptions,
        Replacement,
    };
    use crate::sha256_hex;
    use formatkit_core::text::encode_cp932;

    fn make_rom(size: usize) -> Vec<u8> {
        let mut rom = vec![0xFFu8; size];
        fix_checksum(&mut rom).expect("checksum");
        rom
    }

    fn sjis_charmap_inline() -> serde_json::Value {
        serde_json::json!({
            "schema": "swankit-charmap/1",
            "encoding": "shift-jis",
            "controls": [{ "code": 0, "ends": true }]
        })
    }

    fn ascii_charmap_inline() -> serde_json::Value {
        let entries: Vec<serde_json::Value> = (0x20u8..=0x7Eu8)
            .map(|b| {
                serde_json::json!({
                    "bytes": format!("{b:02x}"),
                    "text": (b as char).to_string()
                })
            })
            .collect();
        serde_json::json!({
            "schema": "swankit-charmap/1",
            "encoding": "table",
            "entries": entries,
            "controls": [{ "code": 0, "ends": true }]
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn make_text_map(
        rom: &[u8],
        id: &str,
        offset: usize,
        length: usize,
        charmap_name: &str,
        charmap_inline: serde_json::Value,
        references: Vec<Reference>,
        free_space: Vec<FreeRange>,
    ) -> AssetMap {
        let mut charmaps = BTreeMap::new();
        charmaps.insert(
            charmap_name.to_owned(),
            CharmapSource {
                builtin: None,
                file: None,
                inline: Some(charmap_inline),
                unit: None,
            },
        );
        let references_complete = !references.is_empty();
        AssetMap {
            schema: SCHEMA.to_owned(),
            rom: RomIdentity {
                sha256: sha256_hex(rom),
                size: Num(rom.len() as u64),
                label: None,
            },
            charmaps,
            palettes: BTreeMap::new(),
            free_space,
            assets: vec![Asset {
                id: id.to_owned(),
                kind: Kind::Text,
                offset: Num(offset as u64),
                length: Some(Num(length as u64)),
                reserved_capacity: None,
                codec: Codec::Raw,
                codec_params: Default::default(),
                address: None,
                format: Format::default(),
                relations: Relations {
                    charmap: Some(charmap_name.to_owned()),
                    ..Default::default()
                },
                references,
                references_complete,
                overlaps: Vec::new(),
                confidence: Confidence::High,
                evidence: Evidence::default(),
                inline_palettes: BTreeMap::new(),
                format_id: None,
            }],
            screens: Vec::new(),
            coverage: None,
        }
    }

    #[test]
    fn export_strings_shift_jis_and_ascii_banks() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1000usize;
        let mut bank = Vec::new();
        bank.extend_from_slice(&encode_cp932("こんにちは").unwrap());
        bank.extend_from_slice(&[0x00, 0x00, 0x00]); // 3 NULs -> max_bytes = 10 + 2 = 12
        bank.extend_from_slice(&encode_cp932("世界").unwrap());
        bank.push(0x00); // 1 NUL -> max_bytes = 4
        rom[bank_off..bank_off + bank.len()].copy_from_slice(&bank);
        fix_checksum(&mut rom).unwrap();

        let map = make_text_map(
            &rom,
            "dialogue.main",
            bank_off,
            bank.len(),
            "sjis",
            sjis_charmap_inline(),
            vec![],
            vec![],
        );

        let doc = export_strings(&rom, &map, "dialogue.main").expect("export");
        assert_eq!(doc.schema, STRINGS_SCHEMA);
        assert_eq!(doc.asset_id.as_deref(), Some("dialogue.main"));
        assert_eq!(doc.mode, StringsMode::InPlace);
        assert_eq!(doc.pad, StringsPad::Nul);
        assert_eq!(doc.records.len(), 2);

        assert_eq!(doc.records[0].index, 0);
        assert_eq!(doc.records[0].offset, Some(0));
        assert_eq!(doc.records[0].rom_offset.as_deref(), Some("0x1000"));
        assert_eq!(doc.records[0].max_bytes, Some(12));
        assert_eq!(doc.records[0].nul_count, Some(3));
        assert_eq!(doc.records[0].orig.as_deref(), Some("こんにちは"));
        assert_eq!(doc.records[0].text, "こんにちは");

        assert_eq!(doc.records[1].index, 1);
        assert_eq!(doc.records[1].offset, Some(13));
        assert_eq!(doc.records[1].rom_offset.as_deref(), Some("0x100d"));
        assert_eq!(doc.records[1].max_bytes, Some(4));
        assert_eq!(doc.records[1].nul_count, Some(1));
        assert_eq!(doc.records[1].orig.as_deref(), Some("世界"));
        assert_eq!(doc.records[1].text, "世界");
    }

    #[test]
    fn in_place_partial_patch_preserves_untouched_pads_shorter_and_rejects_overflow() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1000usize;
        // Rec 0: "HELLO\0\0\0" (max_bytes = 7, slot = 8)
        // Rec 1: "WORLD\0"     (max_bytes = 5, slot = 6)
        // Rec 2: "TEST\0\0"    (max_bytes = 5, slot = 6)
        let bank = b"HELLO\0\0\0WORLD\0TEST\0\0";
        rom[bank_off..bank_off + bank.len()].copy_from_slice(bank);
        fix_checksum(&mut rom).unwrap();

        let map = make_text_map(
            &rom,
            "menu.text",
            bank_off,
            bank.len(),
            "ascii",
            ascii_charmap_inline(),
            vec![],
            vec![],
        );
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();

        // Partial patch: edit only record 0 (shorter, space-padded) and record 2 (shorter, nul-padded).
        // Record 1 is omitted and must remain bit-for-bit identical.
        let patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "asset_id": "menu.text",
            "mode": "in-place",
            "pad": "nul",
            "records": [
                { "index": 0, "text": "HI", "pad": "space" },
                { "index": 2, "text": "OK" }
            ]
        });

        let outcome = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "menu.text".into(),
                input: ReplaceInput::Json(patch),
            },
        )
        .expect("in-place patch");

        let patched_bank = &outcome.rom[bank_off..bank_off + bank.len()];
        assert_eq!(patched_bank, b"HI     \0WORLD\0OK\0\0\0\0");

        // Overflow must hard-fail with index, encoded_bytes, and max_bytes!
        let overflow_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [
                { "index": 1, "text": "TOO_LONG" }
            ]
        });
        let err = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "menu.text".into(),
                input: ReplaceInput::Json(overflow_patch),
            },
        )
        .expect_err("overflow must fail");
        let msg = err.to_string();
        assert!(msg.contains("index 1"), "error should mention index: {msg}");
        assert!(
            msg.contains("encoded_bytes=8"),
            "error should mention encoded_bytes=8: {msg}"
        );
        assert!(
            msg.contains("max_bytes=5"),
            "error should mention max_bytes=5: {msg}"
        );
    }

    #[test]
    fn sequential_mode_in_place_slack_and_relocation_into_free_space() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1000usize;
        let ref_at = 0x0200usize;
        let bank = b"HI\0LONG_STRING\0"; // 15 bytes total
        rom[bank_off..bank_off + bank.len()].copy_from_slice(bank);
        rom[ref_at..ref_at + 2].copy_from_slice(&(bank_off as u16).to_le_bytes());
        fix_checksum(&mut rom).unwrap();

        let map = make_text_map(
            &rom,
            "seq.text",
            bank_off,
            bank.len(),
            "ascii",
            ascii_charmap_inline(),
            vec![Reference {
                at: Num(ref_at as u64),
                width: 2,
                endian: Endian::Little,
                anchor: Anchor::File,
                add: Signed(0),
                shift: 0,
                align: None,
                below: None,
                companion: false,
                form: Default::default(),
                segment_base: None,
                window: None,
                normalize: None,
                kind: "pointer-table-entry".into(),
                bank: None,
                note: None,
            }],
            vec![FreeRange {
                offset: Num(0x4000),
                length: Num(0x0100),
                fill: Some(Num(0xFF)),
                note: None,
            }],
        );
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();

        // 1. Fits via slack in-place: record 0 grows from 2 -> 6 bytes, record 1 shrinks 11 -> 3 bytes.
        let slack_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "sequential",
            "records": [
                { "index": 0, "text": "HELLO!" },
                { "index": 1, "text": "BYE" }
            ]
        });
        let slack_out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "seq.text".into(),
                input: ReplaceInput::Json(slack_patch),
            },
        )
        .expect("sequential in-place via slack");
        assert_eq!(slack_out.map.asset("seq.text").unwrap().offset.0, 0x1000);
        // "HELLO!\0BYE\0" (11 bytes) + 4 bytes zero-padded tail = 15 bytes.
        assert_eq!(
            &slack_out.rom[bank_off..bank_off + bank.len()],
            b"HELLO!\0BYE\0\0\0\0\0"
        );

        // 2. Bank grows past original 15 bytes -> relocates to 0x4000 and rewrites reference!
        let grow_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "sequential",
            "records": [
                { "index": 0, "text": "A_MUCH_LONGER_FIRST_STRING" }
            ]
        });
        let reloc_out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "seq.text".into(),
                input: ReplaceInput::Json(grow_patch),
            },
        )
        .expect("sequential relocation");
        let new_asset = reloc_out.map.asset("seq.text").unwrap();
        assert_eq!(new_asset.offset.0, 0x4000);
        let expected = b"A_MUCH_LONGER_FIRST_STRING\0LONG_STRING\0";
        assert_eq!(&reloc_out.rom[0x4000..0x4000 + expected.len()], expected);
        // Reference at 0x0200 rewritten from 0x1000 -> 0x4000.
        assert_eq!(
            u16::from_le_bytes([reloc_out.rom[ref_at], reloc_out.rom[ref_at + 1]]),
            0x4000
        );
    }

    #[test]
    fn repack_mode_rewrites_pointer_table_in_place_and_relocated() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1000usize;
        let ptr_table_off = 0x0300usize;
        let bank_ref_at = 0x0200usize;
        // Rec 0: "AA\0\0\0\0" (6 bytes), Rec 1: "BB\0\0\0\0" (6 bytes) -> 12 bytes
        let bank = b"AA\0\0\0\0BB\0\0\0\0";
        rom[bank_off..bank_off + bank.len()].copy_from_slice(bank);
        rom[bank_ref_at..bank_ref_at + 2].copy_from_slice(&(bank_off as u16).to_le_bytes());
        // Initial pointer table: [0x1000, 0x1006]
        rom[ptr_table_off..ptr_table_off + 2].copy_from_slice(&0x1000u16.to_le_bytes());
        rom[ptr_table_off + 2..ptr_table_off + 4].copy_from_slice(&0x1006u16.to_le_bytes());
        fix_checksum(&mut rom).unwrap();

        let map = make_text_map(
            &rom,
            "repack.text",
            bank_off,
            bank.len(),
            "ascii",
            ascii_charmap_inline(),
            vec![Reference {
                at: Num(bank_ref_at as u64),
                width: 2,
                endian: Endian::Little,
                anchor: Anchor::File,
                add: Signed(0),
                shift: 0,
                align: None,
                below: None,
                companion: false,
                form: Default::default(),
                segment_base: None,
                window: None,
                normalize: None,
                kind: "code-immediate".into(),
                bank: None,
                note: None,
            }],
            vec![FreeRange {
                offset: Num(0x5000),
                length: Num(0x0100),
                fill: Some(Num(0xFF)),
                note: None,
            }],
        );
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();

        // 1. Repack in-place: "HELLO\0WORLD\0" = 12 bytes (fits at 0x1000).
        let in_place_repack = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "repack",
            "pointer_table": {
                "offset": "0x300",
                "width": 2,
                "endian": "little",
                "base": "0x0"
            },
            "records": [
                { "index": 0, "text": "HELLO" },
                { "index": 1, "text": "WORLD" }
            ]
        });
        let out1 = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "repack.text".into(),
                input: ReplaceInput::Json(in_place_repack),
            },
        )
        .expect("repack in-place");
        assert_eq!(out1.map.asset("repack.text").unwrap().offset.0, 0x1000);
        assert_eq!(&out1.rom[0x1000..0x100c], b"HELLO\0WORLD\0");
        assert_eq!(
            u16::from_le_bytes([out1.rom[ptr_table_off], out1.rom[ptr_table_off + 1]]),
            0x1000
        );
        assert_eq!(
            u16::from_le_bytes([out1.rom[ptr_table_off + 2], out1.rom[ptr_table_off + 3]]),
            0x1006
        );

        // 2. Repack relocated: grows beyond 12 bytes -> relocates to 0x5000, pointer table updated!
        let reloc_repack = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "repack",
            "pointer_table": {
                "offset": "0x300",
                "width": 2,
                "endian": "little",
                "base": "0x0"
            },
            "records": [
                { "index": 0, "text": "FIRST_LONG" },
                { "index": 1, "text": "SECOND_LONG" }
            ]
        });
        let out2 = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "repack.text".into(),
                input: ReplaceInput::Json(reloc_repack),
            },
        )
        .expect("repack relocated");
        assert_eq!(out2.map.asset("repack.text").unwrap().offset.0, 0x5000);
        assert_eq!(&out2.rom[0x5000..0x5017], b"FIRST_LONG\0SECOND_LONG\0");
        assert_eq!(
            u16::from_le_bytes([out2.rom[ptr_table_off], out2.rom[ptr_table_off + 1]]),
            0x5000
        );
        assert_eq!(
            u16::from_le_bytes([out2.rom[ptr_table_off + 2], out2.rom[ptr_table_off + 3]]),
            0x500b
        );
    }

    #[test]
    fn replace_batch_supports_strings_json() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1000usize;
        let bank = b"ALPHA\0BETA\0\0";
        rom[bank_off..bank_off + bank.len()].copy_from_slice(bank);
        fix_checksum(&mut rom).unwrap();

        let map = make_text_map(
            &rom,
            "batch.text",
            bank_off,
            bank.len(),
            "ascii",
            ascii_charmap_inline(),
            vec![],
            vec![],
        );
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();
        let patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 1, "text": "GAMMA" }]
        });
        let out = replace_batch_with(
            &map,
            &charmaps,
            &rom,
            &[BatchReplacement {
                id: "batch.text".into(),
                input: ReplaceInput::Json(patch),
                upright: false,
            }],
            &ReplaceOptions::default(),
        )
        .expect("batch strings patch");
        assert_eq!(&out.rom[bank_off..bank_off + bank.len()], b"ALPHA\0GAMMA\0");
    }

    #[test]
    fn script_sjis_export_and_partial_in_place_patch() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x1200usize;
        let mut bank = Vec::new();
        // Record 0: opcode + Shift-JIS + 2 NULs
        bank.extend_from_slice(&[0x01, 0x05]);
        bank.extend_from_slice(&encode_cp932("こんにちは").unwrap());
        bank.extend_from_slice(&[0x00, 0x00]);
        // Record 1: short control-only record + 1 NUL
        bank.extend_from_slice(&[0xFE, 0x02, 0x00]);
        rom[bank_off..bank_off + bank.len()].copy_from_slice(&bank);
        fix_checksum(&mut rom).unwrap();

        let map = AssetMap {
            schema: SCHEMA.to_owned(),
            rom: RomIdentity {
                sha256: sha256_hex(&rom),
                size: Num(rom.len() as u64),
                label: None,
            },
            charmaps: BTreeMap::new(),
            palettes: BTreeMap::new(),
            free_space: Vec::new(),
            assets: vec![Asset {
                id: "script.bank".to_owned(),
                kind: Kind::Text,
                offset: Num(bank_off as u64),
                length: Some(Num(bank.len() as u64)),
                reserved_capacity: None,
                codec: Codec::Raw,
                codec_params: Default::default(),
                address: None,
                format: Format {
                    text_format: Some("script-sjis".to_owned()),
                    ..Default::default()
                },
                relations: Relations::default(),
                references: Vec::new(),
                references_complete: false,
                overlaps: Vec::new(),
                confidence: Confidence::High,
                evidence: Evidence::default(),
                inline_palettes: BTreeMap::new(),
                format_id: None,
            }],
            screens: Vec::new(),
            coverage: None,
        };
        let charmaps = Charmaps::default();

        let doc = export_strings(&rom, &map, "script.bank").expect("export script-sjis");
        assert_eq!(doc.records.len(), 2);
        assert_eq!(doc.records[0].text, "<0x01><0x05>こんにちは");
        assert_eq!(doc.records[0].max_bytes, Some(13));
        assert_eq!(doc.records[1].text, "<0xFE><0x02>");
        assert_eq!(doc.records[1].max_bytes, Some(2));

        let patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [
                { "index": 0, "text": "<0x01><0x05>おはよう" }
            ]
        });
        let out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "script.bank".into(),
                input: ReplaceInput::Json(patch),
            },
        )
        .expect("patch script-sjis");

        let mut expected = Vec::new();
        expected.extend_from_slice(&[0x01, 0x05]);
        expected.extend_from_slice(&encode_cp932("おはよう").unwrap());
        expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // padded to max_bytes=13 + 1 NUL
        expected.extend_from_slice(&[0xFE, 0x02, 0x00]); // untouched record 1
        assert_eq!(
            &out.rom[bank_off..bank_off + bank.len()],
            expected.as_slice()
        );
    }

    #[test]
    fn compressed_bank_omits_rom_offset_and_roundtrips() {
        let mut rom = make_rom(0x10000);
        let bank_off = 0x2000usize;
        let plain = b"HELLO_WORLD\0GOODBYE_WORLD\0";
        let compressed = ws_compress::lz_rle_7f::encode(plain).expect("compress");
        rom[bank_off..bank_off + compressed.len()].copy_from_slice(&compressed);
        fix_checksum(&mut rom).unwrap();

        let mut map = make_text_map(
            &rom,
            "comp.text",
            bank_off,
            compressed.len(),
            "ascii",
            ascii_charmap_inline(),
            vec![],
            vec![],
        );
        map.assets[0].codec = Codec::LzRle7f;
        let charmaps = Charmaps::load(&map, |_| unreachable!()).unwrap();

        let doc = export_strings(&rom, &map, "comp.text").expect("export compressed");
        assert_eq!(doc.records.len(), 2);
        assert_eq!(doc.records[0].rom_offset, None);
        assert_eq!(doc.records[0].text, "HELLO_WORLD");
        assert_eq!(doc.records[1].text, "GOODBYE_WORLD");

        let patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "HI_WORLD" }]
        });
        let out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "comp.text".into(),
                input: ReplaceInput::Json(patch),
            },
        )
        .expect("replace compressed");
        let re_exported = export_strings(&out.rom, &out.map, "comp.text").expect("re-export");
        assert_eq!(re_exported.records[0].text, "HI_WORLD");
        assert_eq!(re_exported.records[1].text, "GOODBYE_WORLD");
    }

    #[test]
    fn formatkit_v1_text_data_table_entries_export_and_replace() {
        let mut rom = make_rom(0x10000);
        let sjis_off = 0x1000usize;
        let mut sjis_bank = Vec::new();
        sjis_bank.extend_from_slice(&encode_cp932("スタート").unwrap());
        sjis_bank.extend_from_slice(&[0x00, 0x00]); // max_bytes = 9
        sjis_bank.extend_from_slice(&[0x02]);
        sjis_bank.extend_from_slice(&encode_cp932("オプション").unwrap());
        sjis_bank.push(0x00);
        rom[sjis_off..sjis_off + sjis_bank.len()].copy_from_slice(&sjis_bank);

        let ascii_off = 0x1200usize;
        let ascii_bank = b"START\0\0\0\x01OPTIONS\0";
        rom[ascii_off..ascii_off + ascii_bank.len()].copy_from_slice(ascii_bank);

        let raw_table_off = 0x1400usize;
        let raw_table = [0x10u8, 0x20, 0x30, 0x00];
        rom[raw_table_off..raw_table_off + raw_table.len()].copy_from_slice(&raw_table);
        fix_checksum(&mut rom).unwrap();

        let fk_json = serde_json::json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "menu.sjis",
                    "offset": sjis_off,
                    "size": sjis_bank.len(),
                    "status": "mapped",
                    "format_id": "ws.text.shift-jis",
                    "mapping": {
                        "kind": "opaque",
                        "inner_format": "data-table",
                        "opaque_class": "table"
                    }
                },
                {
                    "id": "menu.ascii",
                    "offset": ascii_off,
                    "size": ascii_bank.len(),
                    "status": "mapped",
                    "format_id": "ws.text.ascii",
                    "mapping": {
                        "kind": "opaque",
                        "inner_format": "data-table",
                        "opaque_class": "table"
                    }
                },
                {
                    "id": "plain.table",
                    "offset": raw_table_off,
                    "size": raw_table.len(),
                    "status": "mapped",
                    "format_id": "ws.data.table",
                    "mapping": {
                        "kind": "opaque",
                        "inner_format": "data-table",
                        "opaque_class": "table"
                    }
                }
            ]
        });

        let map = AssetMap::from_json(&serde_json::to_vec(&fk_json).unwrap()).expect("load map");
        // infer_kind must remain untouched: all three entries stay Kind::DataTable.
        assert_eq!(map.asset("menu.sjis").unwrap().kind, Kind::DataTable);
        assert_eq!(map.asset("menu.ascii").unwrap().kind, Kind::DataTable);
        assert_eq!(map.asset("plain.table").unwrap().kind, Kind::DataTable);

        // Plain data-table without ws.text.* format_id is still rejected.
        let err = export_strings(&rom, &map, "plain.table").unwrap_err();
        assert!(err.to_string().contains("got data-table"), "err: {err}");

        // Shift-JIS data-table exports and patches cleanly.
        let sjis_doc = export_strings(&rom, &map, "menu.sjis").expect("export sjis");
        assert_eq!(sjis_doc.records.len(), 2);
        assert_eq!(sjis_doc.records[0].text, "スタート");
        assert_eq!(sjis_doc.records[1].text, "<0x02>オプション");

        let charmaps = Charmaps::default();
        let sjis_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "PLAY" }]
        });
        let out1 = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "menu.sjis".into(),
                input: ReplaceInput::Json(sjis_patch),
            },
        )
        .expect("patch sjis data-table");
        assert!(crate::verify(&out1.map, &charmaps, &out1.rom).unwrap().ok());
        let re_sjis = export_strings(&out1.rom, &out1.map, "menu.sjis").expect("re-export sjis");
        assert_eq!(re_sjis.records[0].text, "PLAY");
        assert_eq!(re_sjis.records[1].text, "<0x02>オプション");

        // ASCII data-table exports and patches cleanly, rejecting non-ASCII edits.
        let ascii_doc = export_strings(&out1.rom, &out1.map, "menu.ascii").expect("export ascii");
        assert_eq!(ascii_doc.records.len(), 2);
        assert_eq!(ascii_doc.records[0].text, "START");
        assert_eq!(ascii_doc.records[1].text, "<0x01>OPTIONS");

        let bad_ascii = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "開始" }]
        });
        assert!(replace(
            &out1.map,
            &charmaps,
            &out1.rom,
            &Replacement {
                id: "menu.ascii".into(),
                input: ReplaceInput::Json(bad_ascii),
            },
        )
        .is_err());

        let ascii_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "GO!" }]
        });
        let out2 = replace(
            &out1.map,
            &charmaps,
            &out1.rom,
            &Replacement {
                id: "menu.ascii".into(),
                input: ReplaceInput::Json(ascii_patch),
            },
        )
        .expect("patch ascii data-table");
        assert!(crate::verify(&out2.map, &charmaps, &out2.rom).unwrap().ok());
        let re_ascii = export_strings(&out2.rom, &out2.map, "menu.ascii").expect("re-export ascii");
        assert_eq!(re_ascii.records[0].text, "GO!");
        assert_eq!(re_ascii.records[1].text, "<0x01>OPTIONS");
    }

    #[test]
    fn compressed_lzss12_ext_shorter_in_place_updates_length_and_verifies() {
        let mut rom = make_rom(0x10000);
        let asset_off = 0x2000usize;
        // High-entropy original payload compresses larger than a repetitive replacement.
        let orig_decoded: Vec<u8> = (0..512u32).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let orig_compressed =
            ws_compress::lzss_12_ext::encode(&orig_decoded).expect("compress orig");
        let new_decoded = vec![0x42u8; orig_decoded.len()];
        let new_compressed = ws_compress::lzss_12_ext::encode(&new_decoded).expect("compress new");
        assert!(
            new_compressed.len() < orig_compressed.len(),
            "expected shorter compressed payload ({} < {})",
            new_compressed.len(),
            orig_compressed.len()
        );

        rom[asset_off..asset_off + orig_compressed.len()].copy_from_slice(&orig_compressed);
        fix_checksum(&mut rom).unwrap();

        let map_json = serde_json::json!({
            "schema": "swankit-asset-map/1",
            "rom": {
                "sha256": sha256_hex(&rom),
                "size": rom.len()
            },
            "assets": [{
                "id": "level.data",
                "kind": "data-table",
                "offset": asset_off,
                "length": orig_compressed.len(),
                "codec": "ws-lzss-12-ext",
                "codec_params": {
                    "decoded_length": orig_decoded.len()
                }
            }]
        });
        let map = AssetMap::from_json(&serde_json::to_vec(&map_json).unwrap()).expect("map");
        let charmaps = Charmaps::default();
        assert!(crate::verify(&map, &charmaps, &rom).unwrap().ok());

        let out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "level.data".into(),
                input: ReplaceInput::Bytes(new_decoded.clone()),
            },
        )
        .expect("shorter lzss-12-ext replace");

        let updated = out.map.asset("level.data").unwrap();
        assert_eq!(updated.length, Some(Num(new_compressed.len() as u64)));
        assert_eq!(
            updated.reserved_capacity,
            Some(Num(orig_compressed.len() as u64))
        );
        let report = crate::verify(&out.map, &charmaps, &out.rom).expect("verify patched");
        assert!(report.ok(), "verify errors: {:?}", report.errors);
        let decoded = crate::data::decode_asset(&out.map, &charmaps, &out.rom, "level.data")
            .expect("re-decode");
        assert_eq!(decoded.decoded, new_decoded);
    }

    #[test]
    fn opaque_other_with_ws_text_format_id_exports_and_patches_while_non_text_rejected() {
        let mut rom = make_rom(0x10000);
        let sjis_off = 0x1000usize;
        let mut sjis_bank = Vec::new();
        sjis_bank.extend_from_slice(&encode_cp932("スタート").unwrap());
        sjis_bank.extend_from_slice(&[0x00, 0x00]);
        sjis_bank.extend_from_slice(&encode_cp932("つづき").unwrap());
        sjis_bank.push(0x00);
        rom[sjis_off..sjis_off + sjis_bank.len()].copy_from_slice(&sjis_bank);

        let raw_off = 0x1200usize;
        let raw_blob = b"BINARY\0DATA\0";
        rom[raw_off..raw_off + raw_blob.len()].copy_from_slice(raw_blob);
        fix_checksum(&mut rom).unwrap();

        let fk_json = serde_json::json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "opaque.sjis",
                    "offset": sjis_off,
                    "size": sjis_bank.len(),
                    "status": "mapped",
                    "format_id": "ws.text.shift-jis",
                    "mapping": {
                        "kind": "opaque",
                        "inner_format": "other",
                        "opaque_class": "other"
                    }
                },
                {
                    "id": "opaque.raw",
                    "offset": raw_off,
                    "size": raw_blob.len(),
                    "status": "mapped",
                    "format_id": "ws.data.raw",
                    "mapping": {
                        "kind": "opaque",
                        "inner_format": "other",
                        "opaque_class": "other"
                    }
                }
            ]
        });
        let map = AssetMap::from_json(&serde_json::to_vec(&fk_json).unwrap()).expect("map");
        assert_eq!(map.asset("opaque.sjis").unwrap().kind, Kind::Other);
        assert_eq!(
            map.asset("opaque.sjis").unwrap().format_id.as_deref(),
            Some("ws.text.shift-jis")
        );
        assert_eq!(map.asset("opaque.raw").unwrap().kind, Kind::Other);
        assert_eq!(map.asset("opaque.raw").unwrap().format_id, None);

        // Non-text Kind::Other entry must still be rejected for export and replace.
        let err = export_strings(&rom, &map, "opaque.raw").unwrap_err();
        assert!(err.to_string().contains("requires a text asset"), "{err}");
        let charmaps = Charmaps::default();
        let dummy_patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "NOPE" }]
        });
        assert!(replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "opaque.raw".into(),
                input: ReplaceInput::Json(dummy_patch),
            },
        )
        .is_err());

        // Kind::Other with ws.text.shift-jis exports, patches, and preserves format_id on round-trip.
        let doc = export_strings(&rom, &map, "opaque.sjis").expect("export opaque sjis");
        assert_eq!(doc.records.len(), 2);
        assert_eq!(doc.records[0].text, "スタート");
        assert_eq!(doc.records[1].text, "つづき");

        let patch = serde_json::json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 0, "text": "START" }]
        });
        let out = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "opaque.sjis".into(),
                input: ReplaceInput::Json(patch),
            },
        )
        .expect("patch opaque sjis");
        assert!(crate::verify(&out.map, &charmaps, &out.rom).unwrap().ok());
        let re = export_strings(&out.rom, &out.map, "opaque.sjis").expect("re-export opaque sjis");
        assert_eq!(re.records[0].text, "START");
        assert_eq!(re.records[1].text, "つづき");

        // Converting back to formatkit.asset-map.v1 preserves ws.text.shift-jis on Kind::Other.
        let fk_out = crate::to_formatkit_v1(&out.map, &out.rom).expect("to formatkit");
        let fk_entry = fk_out
            .entries
            .iter()
            .find(|e| e.id == "opaque.sjis")
            .unwrap();
        assert_eq!(fk_entry.format_id.as_deref(), Some("ws.text.shift-jis"));
    }

    #[test]
    fn custom_terminator_1byte_and_2byte_round_trip_and_validation() {
        // Validation of parse_terminator_hex
        assert_eq!(parse_terminator_hex("00").unwrap(), vec![0x00]);
        assert_eq!(parse_terminator_hex("ff").unwrap(), vec![0xFF]);
        assert_eq!(parse_terminator_hex("0xFF").unwrap(), vec![0xFF]);
        assert_eq!(parse_terminator_hex("ffff").unwrap(), vec![0xFF, 0xFF]);
        assert_eq!(parse_terminator_hex("0x00Fe").unwrap(), vec![0x00, 0xFE]);
        for bad in ["", "   ", "0x", "f", "fff", "010203", "zz", "ff ff", "-01"] {
            assert!(
                parse_terminator_hex(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }

        let mut rom = make_rom(0x10000);
        let bank1_off = 0x1000usize;
        let mut bank1 = Vec::new();
        bank1.extend_from_slice(b"ALPHA");
        bank1.extend_from_slice(&[0xFF, 0xFF]);
        bank1.extend_from_slice(b"BETA");
        bank1.push(0xFF);
        rom[bank1_off..bank1_off + bank1.len()].copy_from_slice(&bank1);

        let bank2_off = 0x1200usize;
        let mut bank2 = Vec::new();
        bank2.extend_from_slice(&encode_cp932("テスト").unwrap()); // 6 bytes
        bank2.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]); // 2 terminators -> max_bytes = 8
        bank2.extend_from_slice(&encode_cp932("おわり").unwrap()); // 6 bytes
        bank2.extend_from_slice(&[0xFF, 0xFF]); // 1 terminator -> max_bytes = 6
        rom[bank2_off..bank2_off + bank2.len()].copy_from_slice(&bank2);
        fix_checksum(&mut rom).unwrap();

        let fk_json = serde_json::json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "text.ff",
                    "offset": bank1_off,
                    "size": bank1.len(),
                    "status": "mapped",
                    "format_id": "ws.text.ascii",
                    "mapping": { "kind": "opaque", "inner_format": "data-table" }
                },
                {
                    "id": "text.ffff",
                    "offset": bank2_off,
                    "size": bank2.len(),
                    "status": "mapped",
                    "format_id": "ws.text.shift-jis",
                    "mapping": { "kind": "opaque", "inner_format": "other" }
                }
            ]
        });
        let map = AssetMap::from_json(&serde_json::to_vec(&fk_json).unwrap()).expect("map");
        let charmaps = Charmaps::default();

        // 1-byte 0xFF terminator round-trip
        let doc1 = export_strings_with_terminator(&rom, &map, &charmaps, "text.ff", &[0xFF])
            .expect("export ff");
        assert_eq!(doc1.terminator.as_deref(), Some("ff"));
        assert_eq!(doc1.records.len(), 2);
        assert_eq!(doc1.records[0].text, "ALPHA");
        assert_eq!(doc1.records[0].max_bytes, Some(6));
        assert_eq!(doc1.records[0].nul_count, Some(2));
        assert_eq!(doc1.records[1].text, "BETA");
        assert_eq!(doc1.records[1].max_bytes, Some(4));

        // Overflow rejected against max_bytes=6
        let overflow1 = serde_json::json!({
            "schema": "swankit.strings/1",
            "terminator": "ff",
            "records": [{ "index": 0, "text": "TOOLONG" }]
        });
        assert!(replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "text.ff".into(),
                input: ReplaceInput::Json(overflow1),
            },
        )
        .is_err());

        // Shorter replacement pads with 0xFF and preserves record 1 bit-for-bit
        let patch1 = serde_json::json!({
            "schema": "swankit.strings/1",
            "terminator": "0xFF",
            "records": [{ "index": 0, "text": "HI" }]
        });
        let out1 = replace(
            &map,
            &charmaps,
            &rom,
            &Replacement {
                id: "text.ff".into(),
                input: ReplaceInput::Json(patch1),
            },
        )
        .expect("patch ff");
        assert_eq!(
            &out1.rom[bank1_off..bank1_off + bank1.len()],
            b"HI\xFF\xFF\xFF\xFF\xFFBETA\xFF"
        );
        let re1 =
            export_strings_with_terminator(&out1.rom, &out1.map, &charmaps, "text.ff", &[0xFF])
                .expect("re-export ff");
        assert_eq!(re1.records.len(), 2);
        assert_eq!(re1.records[0].text, "HI");
        assert_eq!(re1.records[1].text, "BETA");

        // 2-byte 0xFFFF terminator round-trip
        let doc2 = export_strings_with_terminator(
            &out1.rom,
            &out1.map,
            &charmaps,
            "text.ffff",
            &[0xFF, 0xFF],
        )
        .expect("export ffff");
        assert_eq!(doc2.terminator.as_deref(), Some("ffff"));
        assert_eq!(doc2.records.len(), 2);
        assert_eq!(doc2.records[0].text, "テスト");
        assert_eq!(doc2.records[0].max_bytes, Some(8));
        assert_eq!(doc2.records[0].nul_count, Some(2));
        assert_eq!(doc2.records[1].text, "おわり");
        assert_eq!(doc2.records[1].max_bytes, Some(6));

        let patch2 = serde_json::json!({
            "schema": "swankit.strings/1",
            "terminator": "ffff",
            "records": [{ "index": 0, "text": "はい" }]
        });
        let out2 = replace(
            &out1.map,
            &charmaps,
            &out1.rom,
            &Replacement {
                id: "text.ffff".into(),
                input: ReplaceInput::Json(patch2),
            },
        )
        .expect("patch ffff");
        let mut expected2 = Vec::new();
        expected2.extend_from_slice(&encode_cp932("はい").unwrap()); // 4 bytes
        expected2.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // 6 bytes -> total 10
        expected2.extend_from_slice(&encode_cp932("おわり").unwrap());
        expected2.extend_from_slice(&[0xFF, 0xFF]);
        assert_eq!(&out2.rom[bank2_off..bank2_off + bank2.len()], &expected2);
        let re2 = export_strings_with_terminator(
            &out2.rom,
            &out2.map,
            &charmaps,
            "text.ffff",
            &[0xFF, 0xFF],
        )
        .expect("re-export ffff");
        assert_eq!(re2.records.len(), 2);
        assert_eq!(re2.records[0].text, "はい");
        assert_eq!(re2.records[1].text, "おわり");
    }
}
