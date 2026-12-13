//! Replacement by asset id: re-encode with the asset's codec, write in place
//! when the new stored bytes fit, otherwise relocate into declared free space
//! when every reference is known. Nothing is written outside the asset's own
//! range, a declared free range or a declared reference.
use crate::data::{
    allocation_capacity, decode_asset, decode_asset_with_framing, encode_payload_with_framing,
    validate_reservations,
};
use crate::gfx::{
    is_vertical_rom, rotate_cw_90, unrender_tilemap_with, unrender_tiles, Allocation,
};
use crate::map::{AssetMap, Codec, FreeRange, Kind, Num, TileRange};
use crate::refs::{encode_reference, references_for};
use crate::text::Charmaps;
use crate::{check_identity, malformed, sha256_hex};
use formatkit_core::{Image, Result};
use std::collections::BTreeMap;

/// Replacement content in the asset's decoded (editable) form.
#[derive(Debug, Clone)]
pub enum ReplaceInput {
    /// Tiles sheet, tilemap rendering or palette swatch, as extracted.
    Image(Image),
    /// UTF-8 text in the charmap's cell spelling.
    Text(String),
    /// Structured JSON for `ws.data.schema` (edit list or decoded value tree).
    Json(serde_json::Value),
    /// Decoded payload bytes (any kind).
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct Replacement {
    pub id: String,
    pub input: ReplaceInput,
}

/// Policy switches for [`replace_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplaceOptions {
    /// Write text that breaks its declared line limits, reporting warnings.
    pub force: bool,
    /// Give differently edited cells of a shared tile new tiles from the
    /// declared free tile space and rewrite those tilemap cells.
    pub allocate: bool,
}

#[derive(Debug)]
pub struct ReplaceOutcome {
    pub rom: Vec<u8>,
    /// The map rewritten for the patched ROM (identity, moved offsets, free
    /// space), with file-backed character maps inlined for portable reuse.
    pub map: AssetMap,
    /// Human-readable actions taken.
    pub actions: Vec<String>,
    /// Pixels mapped to the nearest palette colour rather than an exact one.
    pub approximated_pixels: usize,
    /// Limits broken under `force`.
    pub warnings: Vec<String>,
}

/// One entry in a batch replacement request.
#[derive(Debug, Clone)]
pub struct BatchReplacement {
    pub id: String,
    pub input: ReplaceInput,
    /// When `true` and the ROM header declares vertical orientation, rotate an
    /// incoming image 90 degrees CW back to native WonderSwan layout before
    /// quantization (palette swatches are never rotated).
    pub upright: bool,
}

/// Per-asset result recorded by [`replace_batch_with`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct BatchReplaceEntry {
    pub id: String,
    pub old_bytes: usize,
    pub new_bytes: usize,
    pub delta_bytes: isize,
    pub approximated_pixels: usize,
    pub actions: Vec<String>,
    pub warnings: Vec<String>,
}

/// Deterministic execution order when a batch contains both `code_mods` and
/// `replacements`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchOrder {
    /// Apply `code_mods` before asset `replacements` (default).
    #[default]
    CodeModsFirst,
    /// Apply asset `replacements` before `code_mods`.
    ReplacementsFirst,
}

/// JSON specification for `replace-batch` (array form or wrapped object form).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(try_from = "BatchSpecRaw")]
pub enum BatchSpec {
    List(Vec<BatchSpecEntry>),
    Wrapped {
        replacements: Vec<BatchSpecEntry>,
        code_mods: Vec<CodeModSpec>,
        order: BatchOrder,
        allow_overlap: bool,
    },
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
enum BatchSpecRaw {
    List(Vec<BatchSpecEntry>),
    Wrapped {
        #[serde(default)]
        replacements: Vec<BatchSpecEntry>,
        #[serde(default, alias = "patches", alias = "hunks")]
        code_mods: Vec<CodeModSpec>,
        #[serde(default)]
        order: BatchOrder,
        #[serde(default)]
        allow_overlap: bool,
    },
}

impl TryFrom<BatchSpecRaw> for BatchSpec {
    type Error = String;

    fn try_from(raw: BatchSpecRaw) -> std::result::Result<Self, Self::Error> {
        match raw {
            BatchSpecRaw::List(list) => Ok(Self::List(list)),
            BatchSpecRaw::Wrapped {
                replacements,
                code_mods,
                order,
                allow_overlap,
            } => {
                if replacements.is_empty() && code_mods.is_empty() {
                    return Err(
                        "wrapped batch spec specifies neither replacements nor code_mods \
                         (expected \"replacements\" and/or \"code_mods\" / \"patches\" / \"hunks\")"
                            .into(),
                    );
                }
                Ok(Self::Wrapped {
                    replacements,
                    code_mods,
                    order,
                    allow_overlap,
                })
            }
        }
    }
}

/// One asset replacement entry in a [`BatchSpec`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct BatchSpecEntry {
    pub id: String,
    #[serde(alias = "from")]
    pub input: String,
    #[serde(default)]
    pub upright: Option<bool>,
    #[serde(default)]
    pub text_framing: Option<String>,
}

/// One code modification entry in a [`BatchSpec`].
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum CodeModSpec {
    /// Raw byte hunk at an explicit ROM offset, with an optional expected-bytes guard.
    Raw {
        #[serde(default, alias = "name")]
        label: Option<String>,
        offset: Num,
        #[serde(deserialize_with = "deserialize_hex_or_bytes")]
        bytes: Vec<u8>,
        #[serde(default, deserialize_with = "deserialize_opt_hex_or_bytes")]
        expected: Option<Vec<u8>>,
    },
    /// External `.ips` or `.bps` patch file path.
    Patch {
        #[serde(default, alias = "name")]
        label: Option<String>,
        patch: String,
    },
}

/// Parse a hex string (with optional spaces, tabs, newlines, commas, or `0x`
/// prefixes) into bytes.
pub fn parse_hex_bytes(s: &str) -> Result<Vec<u8>> {
    let mut digits = String::with_capacity(s.len());
    for token in s.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == '_') {
        if token.is_empty() {
            continue;
        }
        let body = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        if !body.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(malformed(format!("invalid hex token {token:?}")));
        }
        digits.push_str(body);
    }
    if !digits.len().is_multiple_of(2) {
        return Err(malformed(format!(
            "hex byte string must have an even number of hex digits (got {})",
            digits.len()
        )));
    }
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.as_bytes().chunks_exact(2) {
        let pair_str = std::str::from_utf8(pair).map_err(|_| malformed("invalid hex utf8"))?;
        let byte = u8::from_str_radix(pair_str, 16)
            .map_err(|e| malformed(format!("invalid hex byte {pair_str:?}: {e}")))?;
        out.push(byte);
    }
    Ok(out)
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum HexOrBytes {
    Hex(String),
    Bytes(Vec<u8>),
}

fn deserialize_hex_or_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<u8>, D::Error> {
    match <HexOrBytes as serde::Deserialize>::deserialize(deserializer)? {
        HexOrBytes::Hex(s) => parse_hex_bytes(&s).map_err(serde::de::Error::custom),
        HexOrBytes::Bytes(b) => Ok(b),
    }
}

fn deserialize_opt_hex_or_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<u8>>, D::Error> {
    let opt = <Option<HexOrBytes> as serde::Deserialize>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(HexOrBytes::Hex(s)) => parse_hex_bytes(&s)
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(HexOrBytes::Bytes(b)) => Ok(Some(b)),
    }
}

/// A resolved code modification ready to apply to an in-memory ROM buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeMod {
    /// Raw byte hunk at an explicit ROM offset, with optional expected-byte guard.
    Raw {
        label: String,
        offset: usize,
        bytes: Vec<u8>,
        expected: Option<Vec<u8>>,
    },
    /// Binary `.ips` or `.bps` patch bytes (format auto-detected by magic header).
    Patch { label: String, patch_bytes: Vec<u8> },
}

/// Per-code-mod result recorded by [`replace_batch_with_code_mods`] and [`apply_code_mods`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct CodeModReport {
    pub label: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    pub bytes_written: usize,
    pub spans: Vec<(usize, usize)>,
}

/// Aggregate result of [`replace_batch_with`] and [`replace_batch_with_code_mods`].
#[derive(Debug)]
pub struct BatchReplaceOutcome {
    pub rom: Vec<u8>,
    pub map: AssetMap,
    pub entries: Vec<BatchReplaceEntry>,
    pub code_mods_applied: Vec<CodeModReport>,
    pub checksum: u16,
    pub approximated_pixels: usize,
    pub actions: Vec<String>,
    pub warnings: Vec<String>,
}

/// Recompute the footer checksum (sum of all bytes but the last two).
pub fn fix_checksum(rom: &mut [u8]) -> Result<u16> {
    if rom.len() < ws_rom::MIN_ROM_SIZE {
        return Err(malformed("ROM too small for a footer"));
    }
    let n = rom.len() - 2;
    let sum = formatkit_core::checksum::sum_bytes_u16(&rom[..n], 0);
    rom[n..].copy_from_slice(&sum.to_le_bytes());
    Ok(sum)
}

fn palette_from_swatch(image: &Image, old: &[u8], cols: usize) -> Result<Vec<u8>> {
    let row_bytes = cols * 2;
    let rows = old.len() / row_bytes;
    let expected_w = (cols * 8) as u32;
    if image.width != expected_w || image.height as usize != rows * 8 {
        return Err(malformed(format!(
            "palette image must be {expected_w}x{} like the extracted swatch",
            rows * 8
        )));
    }
    let layout = formatkit_pixel::palette::PaletteSwatchLayout::new(cols as u32, 8);
    let sampled = formatkit_pixel::palette::sample_palette_swatch(
        &image.rgba,
        image.width,
        image.height,
        layout,
        rows * cols,
    )
    .map_err(|e| malformed(e.to_string()))?;
    let mut out = Vec::with_capacity(old.len());
    for (idx, rgba) in sampled.into_iter().enumerate() {
        let word = formatkit_pixel::Pixel16Format::Rgb444
            .encode(rgba, formatkit_pixel::ChannelRounding::Nearest);
        let old_word = u16::from_le_bytes([old[idx * 2], old[idx * 2 + 1]]);
        out.extend_from_slice(&((old_word & 0xf000) | word).to_le_bytes());
    }
    Ok(out)
}

/// New decoded payloads keyed by asset id.
#[allow(clippy::type_complexity)]
fn payloads(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    r: &Replacement,
    options: &ReplaceOptions,
    allocated: &mut Vec<Allocation>,
    patched_strings: &mut BTreeMap<String, crate::strings::PatchedStrings>,
) -> Result<(BTreeMap<String, Vec<u8>>, usize)> {
    let asset = map.asset(&r.id)?;
    Ok(match (&r.input, asset.kind) {
        (ReplaceInput::Image(img), Kind::Font) => {
            crate::font::unrender_font(map, charmaps, rom, &r.id, img)?
        }
        (ReplaceInput::Image(img), Kind::Tiles) => unrender_tiles(map, charmaps, rom, &r.id, img)?,
        (ReplaceInput::Image(img), Kind::Tilemap) => {
            let edits = unrender_tilemap_with(map, charmaps, rom, &r.id, img, options.allocate)?;
            *allocated = edits.allocated;
            (edits.payloads, edits.approximated)
        }
        (ReplaceInput::Image(img), Kind::Palette) => {
            let pf = asset.format.palette_format.as_deref().unwrap_or("rgb444");
            if pf != "rgb444" && pf != "rgb444-4color" {
                return Err(malformed(format!(
                    "{}: only rgb444 and rgb444-4color palettes take an image",
                    r.id
                )));
            }
            let old = decode_asset(map, charmaps, rom, &r.id)?.decoded;
            let cols = if pf == "rgb444-4color" { 4 } else { 16 };
            (
                BTreeMap::from([(r.id.clone(), palette_from_swatch(img, &old, cols)?)]),
                0,
            )
        }
        (ReplaceInput::Text(text), Kind::Text) => {
            let old = decode_asset(map, charmaps, rom, &r.id)?.decoded;
            let bytes = charmaps.encode_edit(asset, &old, text)?;
            (BTreeMap::from([(r.id.clone(), bytes)]), 0)
        }
        (ReplaceInput::Json(val), Kind::Text) => {
            let doc = crate::strings::parse_strings_document(val)?;
            let old = decode_asset(map, charmaps, rom, &r.id)?.decoded;
            let patched = crate::strings::patch_strings_payload(asset, charmaps, &old, &doc)?;
            let bytes = patched.payload.clone();
            patched_strings.insert(r.id.clone(), patched);
            (BTreeMap::from([(r.id.clone(), bytes)]), 0)
        }
        (ReplaceInput::Json(val), Kind::DataTable | Kind::Other)
            if crate::strings::supports_strings_asset(asset)
                && (!crate::schema_data::is_schema_data(asset)
                    || crate::strings::is_strings_document(val)) =>
        {
            let doc = crate::strings::parse_strings_document(val)?;
            let old = decode_asset(map, charmaps, rom, &r.id)?.decoded;
            let patched = crate::strings::patch_strings_payload(asset, charmaps, &old, &doc)?;
            let bytes = patched.payload.clone();
            patched_strings.insert(r.id.clone(), patched);
            (BTreeMap::from([(r.id.clone(), bytes)]), 0)
        }
        (ReplaceInput::Json(val), Kind::DataTable) if crate::schema_data::is_schema_data(asset) => {
            let old = decode_asset(map, charmaps, rom, &r.id)?.decoded;
            let bytes = crate::schema_data::patch_schema_json_with_charmaps(
                asset,
                &old,
                val,
                Some(charmaps),
            )?;
            (BTreeMap::from([(r.id.clone(), bytes)]), 0)
        }
        (ReplaceInput::Bytes(bytes), _) => (BTreeMap::from([(r.id.clone(), bytes.clone())]), 0),
        (_, kind) => {
            return Err(malformed(format!(
                "{}: this input type cannot replace a {} asset",
                r.id,
                kind.name()
            )))
        }
    })
}

/// Remove one tile index from a tiles asset's declared free tiles.
fn take_free_tile(map: &mut AssetMap, id: &str, index: usize) -> Result<()> {
    let asset = map
        .assets
        .iter_mut()
        .find(|a| a.id == id)
        .ok_or_else(|| malformed(format!("unknown asset id {id:?}")))?;
    let mut ranges = Vec::new();
    for r in asset.format.free_tiles.take().unwrap_or_default() {
        let (first, count) = (r.first.usize()?, r.count.usize()?);
        if (first..first + count).contains(&index) {
            for (f, c) in [
                (first, index - first),
                (index + 1, first + count - index - 1),
            ] {
                if c > 0 {
                    ranges.push(TileRange {
                        first: Num(f as u64),
                        count: Num(c as u64),
                    });
                }
            }
        } else {
            ranges.push(r);
        }
    }
    asset.format.free_tiles = (!ranges.is_empty()).then_some(ranges);
    Ok(())
}

fn bank(offset: usize) -> usize {
    offset >> 16
}

/// Apply one replacement with default options and fix the checksum.
pub fn replace(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    replacement: &Replacement,
) -> Result<ReplaceOutcome> {
    replace_with(map, charmaps, rom, replacement, &ReplaceOptions::default())
}

fn apply_one_replacement(
    new_map: &mut AssetMap,
    charmaps: &Charmaps,
    out: &mut [u8],
    replacement: &Replacement,
    options: &ReplaceOptions,
    written_spans: &mut Vec<(String, usize, usize)>,
) -> Result<BatchReplaceEntry> {
    let snapshot_map = new_map.clone();
    let footer_start = out.len().saturating_sub(ws_rom::FOOTER_SIZE);
    let mut allocated = Vec::new();
    let mut patched_strings = BTreeMap::new();
    let (decoded, approximated_pixels) = payloads(
        &snapshot_map,
        charmaps,
        out,
        replacement,
        options,
        &mut allocated,
        &mut patched_strings,
    )?;
    let mut warnings = Vec::new();
    for (id, payload) in &decoded {
        let asset = snapshot_map.asset(id)?;
        if asset.kind == Kind::Text {
            let broken = charmaps.limit_violations(&snapshot_map, asset, payload)?;
            if !broken.is_empty() && !options.force {
                return Err(malformed(format!(
                    "{}; refused (shorten or break the line, or force)",
                    broken.join("; ")
                )));
            }
            warnings.extend(broken);
        }
    }
    let mut actions = Vec::new();
    for (tiles, index, slot, cells) in &allocated {
        take_free_tile(new_map, tiles, *index)?;
        actions.push(format!(
            "{tiles}: free tile {index} (VRAM slot {slot}) allocated for {} cells {cells:?}",
            replacement.id
        ));
    }
    let mut old_bytes = 0usize;
    let mut new_bytes = 0usize;
    for (id, payload) in &decoded {
        let asset = snapshot_map.asset(id)?;
        let (old, framing) = decode_asset_with_framing(&snapshot_map, charmaps, out, id)?;
        if old.offset + old.length > footer_start {
            return Err(malformed(format!(
                "{id}: asset range overlaps the ROM footer"
            )));
        }
        let payload_prefix_len = framing.codec_header.len() + framing.format_header.len();
        old_bytes += old.length;
        if *payload == old.decoded {
            new_bytes += old.length;
            actions.push(format!("{id}: unchanged"));
            if let Some(ps) = patched_strings.get(id) {
                if let Some(pt) = &ps.pointer_table {
                    let (pt_spans, pt_action) = crate::strings::rewrite_pointer_table(
                        id,
                        pt,
                        &ps.record_offsets,
                        old.offset,
                        payload_prefix_len,
                        out,
                        footer_start,
                    )?;
                    written_spans.extend(pt_spans);
                    actions.push(pt_action);
                }
            }
            continue;
        }
        let stored = encode_payload_with_framing(asset, payload, Some(&framing))?;
        let capacity = allocation_capacity(asset, old.offset, old.length, out.len())?;
        let is_raw_script_text = asset.codec == Codec::Raw
            && (crate::script_sjis::is_script_sjis(asset)
                || (asset.kind == Kind::Text && asset.relations.charmap.is_none()));
        if stored.len() <= capacity {
            new_bytes += stored.len();
            out[old.offset..old.offset + stored.len()].copy_from_slice(&stored);
            let mut written_end = old.offset + stored.len();
            if let Some(pad) = asset.format.pad {
                let pad = u8::try_from(pad.0).map_err(|_| malformed("pad must be a byte"))?;
                out[old.offset + stored.len()..old.offset + capacity].fill(pad);
                written_end = old.offset + capacity;
            } else if is_raw_script_text && stored.len() < capacity {
                let pad = asset
                    .format
                    .terminators
                    .as_deref()
                    .and_then(|t| t.first())
                    .and_then(|seq| seq.first().copied())
                    .unwrap_or(0x00);
                out[old.offset + stored.len()..old.offset + capacity].fill(pad);
                written_end = old.offset + capacity;
            }
            written_spans.push((id.clone(), old.offset, written_end));
            // A compressed or self-delimited stream's declared length is its
            // consumed extent.
            let tracks_consumed_length = asset.codec != Codec::Raw || is_raw_script_text;
            if let Some(a) = new_map.assets.iter_mut().find(|a| a.id == *id) {
                if asset.reserved_capacity.is_some()
                    || (a.length.is_some() && tracks_consumed_length)
                {
                    a.length = Some(Num(stored.len() as u64));
                }
                if capacity > stored.len()
                    && (asset.reserved_capacity.is_some() || tracks_consumed_length)
                {
                    // The verified original stored extent is an allocation
                    // proof even when its length was inferred from a terminator.
                    a.reserved_capacity = Some(Num(capacity as u64));
                }
            }
            actions.push(format!(
                "{id}: in place at {:#x}, {} of {} stored bytes",
                old.offset,
                stored.len(),
                capacity
            ));
            if let Some(ps) = patched_strings.get(id) {
                if let Some(pt) = &ps.pointer_table {
                    let (pt_spans, pt_action) = crate::strings::rewrite_pointer_table(
                        id,
                        pt,
                        &ps.record_offsets,
                        old.offset,
                        payload_prefix_len,
                        out,
                        footer_start,
                    )?;
                    written_spans.extend(pt_spans);
                    actions.push(pt_action);
                }
            }
            continue;
        }
        // Relocation: every pointer must be known and expressible at the target.
        let refs = references_for(&snapshot_map, id)?;
        if !asset.references_complete || refs.is_empty() {
            return Err(malformed(format!(
                "{id}: needs {} stored bytes but has {}; relocation requires references_complete \
                 with every reference listed",
                stored.len(),
                capacity
            )));
        }
        let crosses_before = bank(old.offset) != bank(old.offset + old.length - 1);
        let mut chosen = None;
        'ranges: for (ri, free) in new_map.free_space.iter().enumerate() {
            let (start, len) = (free.offset.usize()?, free.length.usize()?);
            let end = start
                .checked_add(len)
                .filter(|&end| end <= footer_start)
                .ok_or_else(|| malformed("free range is outside the cartridge data area"))?;
            let mut at = start;
            while at <= end && stored.len() <= end - at {
                let crosses = bank(at) != bank(at + stored.len() - 1);
                let fits = (!crosses || crosses_before)
                    && refs
                        .iter()
                        .all(|r| encode_reference(&r.encoding, at, old.offset, out.len()).is_ok());
                if fits {
                    chosen = Some((ri, at));
                    break 'ranges;
                }
                // Advance to the next alignment or bank that could satisfy the references.
                let align = refs
                    .iter()
                    .map(|r| r.encoding.align.map_or(1, |a| a.0.max(1) as usize))
                    .max()
                    .unwrap_or(1);
                at = if crosses {
                    (bank(at) + 1) << 16
                } else {
                    (at / align + 1) * align
                };
            }
        }
        let (ri, at) = chosen.ok_or_else(|| {
            malformed(format!(
                "{id}: no declared free range holds {} bytes within the references' bank/segment limits",
                stored.len()
            ))
        })?;
        new_bytes += stored.len();
        out[at..at + stored.len()].copy_from_slice(&stored);
        written_spans.push((id.clone(), at, at + stored.len()));
        for r in &refs {
            let bytes = encode_reference(&r.encoding, at, old.offset, out.len())?;
            let end = r.at + bytes.len();
            if end > out.len() {
                return Err(malformed(format!(
                    "{id}: reference at {:#x} beyond ROM",
                    r.at
                )));
            }
            if end > footer_start {
                return Err(malformed(format!(
                    "{id}: reference at {:#x} overlaps the ROM footer",
                    r.at
                )));
            }
            out[r.at..end].copy_from_slice(&bytes);
            written_spans.push((id.clone(), r.at, end));
        }
        // Shrink the used free range; the old slot becomes free space.
        let free = new_map.free_space.remove(ri);
        let (fs, fl) = (free.offset.usize()?, free.length.usize()?);
        if at > fs {
            new_map.free_space.push(FreeRange {
                offset: Num(fs as u64),
                length: Num((at - fs) as u64),
                fill: free.fill,
                note: free.note.clone(),
            });
        }
        let tail = at + stored.len();
        if tail < fs + fl {
            new_map.free_space.push(FreeRange {
                offset: Num(tail as u64),
                length: Num((fs + fl - tail) as u64),
                fill: free.fill,
                note: free.note.clone(),
            });
        }
        new_map.free_space.push(FreeRange {
            offset: Num(old.offset as u64),
            length: Num(old.length as u64),
            fill: None,
            note: Some(format!("released by relocating {id}")),
        });
        new_map.free_space.sort_by_key(|f| f.offset);
        if let Some(a) = new_map.assets.iter_mut().find(|a| a.id == *id) {
            a.offset = Num(at as u64);
            // The new allocation proves only the encoded extent. Old spare
            // capacity belongs to the old location and never follows a pointer.
            a.reserved_capacity = None;
            if a.length.is_some() {
                a.length = Some(Num(stored.len() as u64));
            }
        }
        actions.push(format!(
            "{id}: relocated {:#x} -> {at:#x} ({} -> {} stored bytes), {} references rewritten",
            old.offset,
            old.length,
            stored.len(),
            refs.len()
        ));
        if let Some(ps) = patched_strings.get(id) {
            if let Some(pt) = &ps.pointer_table {
                let (pt_spans, pt_action) = crate::strings::rewrite_pointer_table(
                    id,
                    pt,
                    &ps.record_offsets,
                    at,
                    payload_prefix_len,
                    out,
                    footer_start,
                )?;
                written_spans.extend(pt_spans);
                actions.push(pt_action);
            }
        }
    }
    let delta_bytes = new_bytes as isize - old_bytes as isize;
    Ok(BatchReplaceEntry {
        id: replacement.id.clone(),
        old_bytes,
        new_bytes,
        delta_bytes,
        approximated_pixels,
        actions,
        warnings,
    })
}

/// Apply one replacement and fix the checksum.
pub fn replace_with(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    replacement: &Replacement,
    options: &ReplaceOptions,
) -> Result<ReplaceOutcome> {
    check_identity(map, rom)?;
    validate_reservations(map, charmaps, rom)?;
    let mut out = rom.to_vec();
    let mut new_map = map.clone();
    let mut written_spans = Vec::new();
    let entry = apply_one_replacement(
        &mut new_map,
        charmaps,
        &mut out,
        replacement,
        options,
        &mut written_spans,
    )?;
    let mut actions = entry.actions;
    let sum = fix_checksum(&mut out)?;
    actions.push(format!("footer checksum {sum:#06x}"));
    new_map.rom.sha256 = sha256_hex(&out);
    validate_reservations(&new_map, charmaps, &out)?;
    charmaps.inline_files(&mut new_map)?;
    Ok(ReplaceOutcome {
        rom: out,
        map: new_map,
        actions,
        approximated_pixels: entry.approximated_pixels,
        warnings: entry.warnings,
    })
}

fn fmt_hex_preview(bytes: &[u8]) -> String {
    const MAX_PREVIEW: usize = 16;
    let shown = bytes.len().min(MAX_PREVIEW);
    let mut s = bytes[..shown]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bytes.len() > MAX_PREVIEW {
        s.push_str(&format!(" ... ({} bytes total)", bytes.len()));
    }
    s
}

fn diff_spans(before: &[u8], after: &[u8]) -> Vec<(usize, usize)> {
    let common = before.len().min(after.len());
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for i in 0..common {
        if before[i] != after[i] {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            spans.push((s, i));
        }
    }
    if let Some(s) = start.take() {
        spans.push((s, common));
    }
    if after.len() > common {
        if let Some(last) = spans.last_mut().filter(|(_, e)| *e == common) {
            last.1 = after.len();
        } else {
            spans.push((common, after.len()));
        }
    }
    spans
}

fn diff_spans_excluding_checksum(before: &[u8], after: &[u8]) -> Vec<(usize, usize)> {
    let checksum_start = after.len().saturating_sub(2);
    let mut spans = diff_spans(before, after);
    spans.retain_mut(|(s, e)| {
        if *e > checksum_start {
            *e = checksum_start;
        }
        *s < *e
    });
    spans
}

fn ranges_overlap(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fn check_code_mod_asset_collisions(
    code_reports: &[CodeModReport],
    asset_spans: &[(String, usize, usize)],
) -> Result<()> {
    for report in code_reports {
        for &(cs, ce) in &report.spans {
            if cs >= ce {
                continue;
            }
            for (asset_id, as_, ae) in asset_spans {
                if as_ >= ae {
                    continue;
                }
                if ranges_overlap((cs, ce), (*as_, *ae)) {
                    return Err(malformed(format!(
                        "byte-range collision between code mod {:?} ({cs:#x}..{ce:#x}) and asset {:?} ({as_:#x}..{ae:#x}); pass --allow-overlap to permit overlapping writes",
                        report.label, asset_id
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Apply one or more [`CodeMod`] entries directly onto `rom` in order,
/// returning a per-mod report of modified spans. Does not fix the ROM footer
/// checksum; callers should call [`fix_checksum`] once all edits are applied.
pub fn apply_code_mods(rom: &mut Vec<u8>, code_mods: &[CodeMod]) -> Result<Vec<CodeModReport>> {
    let base_rom = rom.clone();
    apply_code_mods_with_base(rom, &base_rom, code_mods, &[], false)
}

fn apply_code_mods_with_base(
    rom: &mut Vec<u8>,
    base_rom: &[u8],
    code_mods: &[CodeMod],
    prior_asset_spans: &[(String, usize, usize)],
    allow_overlap: bool,
) -> Result<Vec<CodeModReport>> {
    let mut reports = Vec::with_capacity(code_mods.len());
    for (idx, cm) in code_mods.iter().enumerate() {
        match cm {
            CodeMod::Raw {
                label,
                offset,
                bytes,
                expected,
            } => {
                let tag = if label.is_empty() {
                    format!("code_mod[{idx}]")
                } else {
                    label.clone()
                };
                let footer_start = rom.len().saturating_sub(ws_rom::FOOTER_SIZE);
                let end = offset
                    .checked_add(bytes.len())
                    .ok_or_else(|| malformed(format!("{tag}: offset + length overflow")))?;
                if end > rom.len() {
                    return Err(malformed(format!(
                        "{tag}: write range {offset:#x}..{end:#x} exceeds ROM size {:#x}",
                        rom.len()
                    )));
                }
                if !bytes.is_empty() && end > footer_start {
                    return Err(malformed(format!(
                        "{tag}: write range {offset:#x}..{end:#x} overlaps the ROM footer ({footer_start:#x}..{:#x})",
                        rom.len()
                    )));
                }
                if let Some(exp) = expected {
                    let exp_end = offset
                        .checked_add(exp.len())
                        .ok_or_else(|| malformed(format!("{tag}: expected length overflow")))?;
                    if exp_end > rom.len() {
                        return Err(malformed(format!(
                            "{tag}: expected range {offset:#x}..{exp_end:#x} exceeds ROM size {:#x}",
                            rom.len()
                        )));
                    }
                    let actual = &rom[*offset..exp_end];
                    if actual != exp.as_slice() {
                        return Err(malformed(format!(
                            "{tag}: expected bytes mismatch at {offset:#x}: expected [{}], found [{}]",
                            fmt_hex_preview(exp),
                            fmt_hex_preview(actual)
                        )));
                    }
                }
                rom[*offset..end].copy_from_slice(bytes);
                let spans = if bytes.is_empty() {
                    Vec::new()
                } else {
                    vec![(*offset, end)]
                };
                reports.push(CodeModReport {
                    label: tag,
                    kind: "raw",
                    offset: Some(*offset),
                    bytes_written: bytes.len(),
                    spans,
                });
            }
            CodeMod::Patch { label, patch_bytes } => {
                let tag = if label.is_empty() {
                    format!("code_mod[{idx}]")
                } else {
                    label.clone()
                };
                let before = rom.clone();
                match ws_patch::PatchFormat::detect(patch_bytes) {
                    Some(ws_patch::PatchFormat::Ips) => {
                        let patch = ws_patch::Patch::parse(patch_bytes)
                            .map_err(|e| malformed(format!("{tag}: invalid IPS patch: {e}")))?;
                        let after = patch
                            .apply(
                                &before,
                                ws_patch::ApplyOptions::default(),
                                ws_patch::DEFAULT_MAX_OUTPUT_SIZE,
                            )
                            .map_err(|e| malformed(format!("{tag}: IPS apply failed: {e}")))?;
                        if after.len() < ws_rom::MIN_ROM_SIZE {
                            return Err(malformed(format!(
                                "{tag}: patched ROM size {} is smaller than minimum WonderSwan ROM size {}",
                                after.len(),
                                ws_rom::MIN_ROM_SIZE
                            )));
                        }
                        let spans = diff_spans_excluding_checksum(&before, &after);
                        let bytes_written: usize = spans.iter().map(|(s, e)| e - s).sum();
                        *rom = after;
                        reports.push(CodeModReport {
                            label: tag,
                            kind: "ips",
                            offset: spans.first().map(|(s, _)| *s),
                            bytes_written,
                            spans,
                        });
                    }
                    Some(ws_patch::PatchFormat::Bps) => {
                        let patch = ws_patch::bps::BpsPatch::parse(patch_bytes)
                            .map_err(|e| malformed(format!("{tag}: invalid BPS patch: {e}")))?;
                        let max_out = before.len().max(base_rom.len()).max(64 * 1024 * 1024);
                        match patch.apply(&before, max_out) {
                            Ok(after) => {
                                if after.len() < ws_rom::MIN_ROM_SIZE {
                                    return Err(malformed(format!(
                                        "{tag}: patched ROM size {} is smaller than minimum WonderSwan ROM size {}",
                                        after.len(),
                                        ws_rom::MIN_ROM_SIZE
                                    )));
                                }
                                let spans = diff_spans_excluding_checksum(&before, &after);
                                let bytes_written: usize = spans.iter().map(|(s, e)| e - s).sum();
                                *rom = after;
                                reports.push(CodeModReport {
                                    label: tag,
                                    kind: "bps",
                                    offset: spans.first().map(|(s, _)| *s),
                                    bytes_written,
                                    spans,
                                });
                            }
                            Err(direct_err)
                                if direct_err.to_string().contains("source CRC-32 mismatch")
                                    && before.as_slice() != base_rom =>
                            {
                                if patch.target_size < ws_rom::MIN_ROM_SIZE {
                                    return Err(malformed(format!(
                                        "{tag}: patched ROM size {} is smaller than minimum WonderSwan ROM size {}",
                                        patch.target_size,
                                        ws_rom::MIN_ROM_SIZE
                                    )));
                                }
                                if patch.target_size < before.len() {
                                    return Err(malformed(format!(
                                        "{tag}: BPS base-ROM splice cannot shrink ROM from {} to {} bytes",
                                        before.len(),
                                        patch.target_size
                                    )));
                                }
                                let checksum_start = patch.target_size.saturating_sub(2);
                                let checksum_range = checksum_start..patch.target_size;
                                let ignored = std::slice::from_ref(&checksum_range);
                                let mut excluded = Vec::new();
                                if !allow_overlap {
                                    for &(_, as_, ae) in prior_asset_spans {
                                        if as_ < ae {
                                            excluded.push(as_..ae);
                                        }
                                    }
                                    for prev in &reports {
                                        for &(ps, pe) in &prev.spans {
                                            if ps < pe {
                                                excluded.push(ps..pe);
                                            }
                                        }
                                    }
                                }
                                let spliced = patch
                                    .splice_against_base_with(
                                        base_rom,
                                        &before,
                                        ws_patch::bps::BpsSpliceOptions {
                                            excluded: &excluded,
                                            ignored,
                                            reject_target_conflicts: !allow_overlap,
                                        },
                                        max_out,
                                    )
                                    .map_err(|e| {
                                        let msg = e.to_string();
                                        if !allow_overlap
                                            && (msg.contains("overlaps excluded range")
                                                || msg.contains("BPS splice conflict")
                                                || msg.contains("BPS splice appended tail conflict")
                                                || msg.contains("BPS splice truncated tail"))
                                        {
                                            malformed(format!(
                                                "{tag}: byte-range collision: {msg}; pass --allow-overlap to permit overlapping writes"
                                            ))
                                        } else {
                                            malformed(format!("{tag}: BPS apply failed: {msg}"))
                                        }
                                    })?;
                                let spans: Vec<(usize, usize)> =
                                    spliced.spans.iter().map(|s| (s.start, s.end)).collect();
                                let bytes_written: usize = spans.iter().map(|(s, e)| e - s).sum();
                                *rom = spliced.bytes;
                                reports.push(CodeModReport {
                                    label: tag,
                                    kind: "bps",
                                    offset: spans.first().map(|(s, _)| *s),
                                    bytes_written,
                                    spans,
                                });
                            }
                            Err(e) => {
                                return Err(malformed(format!("{tag}: BPS apply failed: {e}")));
                            }
                        }
                    }
                    _ => {
                        return Err(malformed(format!(
                            "{tag}: unrecognized patch format (expected IPS or BPS1)"
                        )));
                    }
                }
            }
        }
    }
    Ok(reports)
}

/// Apply a sequence of replacements in memory, validating the input ROM
/// identity once up front and recomputing the 16-bit footer checksum once at
/// the end.
pub fn replace_batch_with(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    replacements: &[BatchReplacement],
    options: &ReplaceOptions,
) -> Result<BatchReplaceOutcome> {
    replace_batch_with_code_mods(
        map,
        charmaps,
        rom,
        replacements,
        &[],
        BatchOrder::CodeModsFirst,
        false,
        options,
    )
}

/// Apply a batch of code modifications (`code_mods`) and asset `replacements`
/// in deterministic `order`, guarding against byte-range collisions unless
/// `allow_overlap` is `true`, and recomputing the 16-bit footer checksum once
/// at the end.
#[allow(clippy::too_many_arguments)]
pub fn replace_batch_with_code_mods(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    replacements: &[BatchReplacement],
    code_mods: &[CodeMod],
    order: BatchOrder,
    allow_overlap: bool,
    options: &ReplaceOptions,
) -> Result<BatchReplaceOutcome> {
    check_identity(map, rom)?;
    validate_reservations(map, charmaps, rom)?;
    let vertical = is_vertical_rom(rom);

    // Pre-collect the original ROM spans of every queued asset replacement so
    // raw code hunks colliding with a queued asset are caught cleanly before
    // any bytes are mutated.
    let mut queued_asset_spans: Vec<(String, usize, usize)> = Vec::new();
    for item in replacements {
        let stored = decode_asset(map, charmaps, rom, &item.id)?;
        queued_asset_spans.push((
            item.id.clone(),
            stored.offset,
            stored.offset + stored.length,
        ));
    }
    if !allow_overlap {
        for (idx, cm) in code_mods.iter().enumerate() {
            if let CodeMod::Raw {
                label,
                offset,
                bytes,
                ..
            } = cm
            {
                if bytes.is_empty() {
                    continue;
                }
                let end = offset.saturating_add(bytes.len());
                let tag = if label.is_empty() {
                    format!("code_mod[{idx}]")
                } else {
                    label.clone()
                };
                for (asset_id, as_, ae) in &queued_asset_spans {
                    if ranges_overlap((*offset, end), (*as_, *ae)) {
                        return Err(malformed(format!(
                            "byte-range collision between code mod {tag:?} ({offset:#x}..{end:#x}) and asset {asset_id:?} ({as_:#x}..{ae:#x}); pass --allow-overlap to permit overlapping writes"
                        )));
                    }
                }
            }
        }
    }

    let mut out = rom.to_vec();
    let mut new_map = map.clone();
    let mut entries = Vec::with_capacity(replacements.len());
    let code_mods_applied;
    let mut actions = Vec::new();
    let mut warnings = Vec::new();
    let mut approximated_pixels = 0usize;
    let mut written_asset_spans: Vec<(String, usize, usize)> = Vec::new();

    let run_replacements = |new_map: &mut AssetMap,
                            out: &mut [u8],
                            entries: &mut Vec<BatchReplaceEntry>,
                            actions: &mut Vec<String>,
                            warnings: &mut Vec<String>,
                            approximated_pixels: &mut usize,
                            written_asset_spans: &mut Vec<(String, usize, usize)>|
     -> Result<()> {
        for item in replacements {
            let asset = new_map.asset(&item.id)?;
            let input = match (
                &item.input,
                item.upright && vertical && asset.kind != Kind::Palette,
            ) {
                (ReplaceInput::Image(img), true) => ReplaceInput::Image(rotate_cw_90(img)?),
                (other, _) => other.clone(),
            };
            let rep = Replacement {
                id: item.id.clone(),
                input,
            };
            let entry =
                apply_one_replacement(new_map, charmaps, out, &rep, options, written_asset_spans)?;
            *approximated_pixels += entry.approximated_pixels;
            actions.extend(entry.actions.iter().cloned());
            warnings.extend(entry.warnings.iter().cloned());
            entries.push(entry);
        }
        Ok(())
    };

    match order {
        BatchOrder::CodeModsFirst => {
            code_mods_applied =
                apply_code_mods_with_base(&mut out, rom, code_mods, &[], allow_overlap)?;
            for rep in &code_mods_applied {
                actions.push(format!(
                    "code_mod {} ({}): {} bytes written",
                    rep.label, rep.kind, rep.bytes_written
                ));
            }
            if !allow_overlap {
                check_code_mod_asset_collisions(&code_mods_applied, &queued_asset_spans)?;
            }
            run_replacements(
                &mut new_map,
                &mut out,
                &mut entries,
                &mut actions,
                &mut warnings,
                &mut approximated_pixels,
                &mut written_asset_spans,
            )?;
        }
        BatchOrder::ReplacementsFirst => {
            run_replacements(
                &mut new_map,
                &mut out,
                &mut entries,
                &mut actions,
                &mut warnings,
                &mut approximated_pixels,
                &mut written_asset_spans,
            )?;
            code_mods_applied = apply_code_mods_with_base(
                &mut out,
                rom,
                code_mods,
                &written_asset_spans,
                allow_overlap,
            )?;
            for rep in &code_mods_applied {
                actions.push(format!(
                    "code_mod {} ({}): {} bytes written",
                    rep.label, rep.kind, rep.bytes_written
                ));
            }
        }
    }

    if !allow_overlap {
        check_code_mod_asset_collisions(&code_mods_applied, &written_asset_spans)?;
        check_code_mod_asset_collisions(&code_mods_applied, &queued_asset_spans)?;
    }

    let checksum = fix_checksum(&mut out)?;
    actions.push(format!("footer checksum {checksum:#06x}"));
    new_map.rom.size = Num(out.len() as u64);
    new_map.rom.sha256 = sha256_hex(&out);
    validate_reservations(&new_map, charmaps, &out)?;
    charmaps.inline_files(&mut new_map)?;
    Ok(BatchReplaceOutcome {
        rom: out,
        map: new_map,
        entries,
        code_mods_applied,
        checksum,
        approximated_pixels,
        actions,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_rom_and_map(asset_off: usize, asset_bytes: &[u8]) -> (Vec<u8>, AssetMap) {
        let mut rom = vec![0x00u8; ws_rom::MIN_ROM_SIZE];
        rom[0x0100..0x0104].copy_from_slice(&[0x74, 0x05, 0x90, 0xC3]);
        rom[asset_off..asset_off + asset_bytes.len()].copy_from_slice(asset_bytes);
        fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);
        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "blob_a",
                "kind": "other",
                "offset": asset_off,
                "length": asset_bytes.len(),
                "codec": "raw"
            }]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        (rom, map)
    }

    #[test]
    fn code_mods_raw_hunk_expected_guard_and_spec_aliases() {
        let (rom, map) = synthetic_rom_and_map(0x0200, b"ABCD");
        let cm = Charmaps::default();

        // Parse spec using "patches" alias, hex string with spaces, and byte array.
        let spec_json = serde_json::json!({
            "patches": [
                {
                    "label": "nop_branch",
                    "offset": "0x0100",
                    "bytes": "90 90",
                    "expected": "74 05"
                },
                {
                    "label": "ret_patch",
                    "offset": 0x0103u64,
                    "bytes": [0xCB],
                    "expected": [0xC3]
                }
            ],
            "replacements": []
        });
        let spec: BatchSpec = serde_json::from_value(spec_json).unwrap();
        let code_mods: Vec<CodeMod> = match spec {
            BatchSpec::Wrapped { code_mods, .. } => code_mods
                .into_iter()
                .map(|c| match c {
                    CodeModSpec::Raw {
                        label,
                        offset,
                        bytes,
                        expected,
                    } => CodeMod::Raw {
                        label: label.unwrap(),
                        offset: offset.usize().unwrap(),
                        bytes,
                        expected,
                    },
                    _ => unreachable!(),
                })
                .collect(),
            _ => unreachable!(),
        };

        let out = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"WXYZ".to_vec()),
                upright: false,
            }],
            &code_mods,
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap();
        assert_eq!(&out.rom[0x0100..0x0104], &[0x90, 0x90, 0x90, 0xCB]);
        assert_eq!(&out.rom[0x0200..0x0204], b"WXYZ");
        assert_eq!(out.code_mods_applied.len(), 2);
        assert_eq!(out.entries.len(), 1);
        // Footer checksum is valid.
        let n = out.rom.len() - 2;
        let expected_sum = formatkit_core::checksum::sum_bytes_u16(&out.rom[..n], 0);
        assert_eq!(out.checksum, expected_sum);
        assert_eq!(
            u16::from_le_bytes([out.rom[n], out.rom[n + 1]]),
            expected_sum
        );

        // Expected-bytes mismatch is rejected cleanly.
        let bad_mod = CodeMod::Raw {
            label: "bad_guard".into(),
            offset: 0x0100,
            bytes: vec![0x90, 0x90],
            expected: Some(vec![0x75, 0x05]),
        };
        let err = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[],
            &[bad_mod],
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("expected bytes mismatch"));
    }

    #[test]
    fn code_mods_ips_and_bps_combined_with_asset_replacement_and_collision_guard() {
        let (rom, map) = synthetic_rom_and_map(0x0200, b"ABCD");
        let cm = Charmaps::default();

        // Create a real BPS1 patch modifying 0x0180..0x0184.
        let mut target_bps = rom.clone();
        target_bps[0x0180..0x0184].copy_from_slice(&[0xB8, 0x34, 0x12, 0x90]);
        let bps_bytes = ws_patch::bps::BpsPatch::create(&rom, &target_bps, None);

        // Create a real IPS patch modifying 0x0190..0x0192.
        let mut target_ips = target_bps.clone();
        target_ips[0x0190..0x0192].copy_from_slice(&[0xEB, 0xFE]);
        let ips_bytes = ws_patch::create(&target_bps, &target_ips).unwrap();

        let out = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"1234".to_vec()),
                upright: false,
            }],
            &[
                CodeMod::Patch {
                    label: "hook_bps".into(),
                    patch_bytes: bps_bytes,
                },
                CodeMod::Patch {
                    label: "hook_ips".into(),
                    patch_bytes: ips_bytes,
                },
            ],
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap();
        assert_eq!(&out.rom[0x0180..0x0184], &[0xB8, 0x34, 0x12, 0x90]);
        assert_eq!(&out.rom[0x0190..0x0192], &[0xEB, 0xFE]);
        assert_eq!(&out.rom[0x0200..0x0204], b"1234");
        assert_eq!(out.code_mods_applied[0].kind, "bps");
        assert_eq!(out.code_mods_applied[1].kind, "ips");

        // Collision between a raw code hunk and queued asset replacement is rejected by default.
        let colliding = CodeMod::Raw {
            label: "overlap_hunk".into(),
            offset: 0x0202,
            bytes: vec![0x90, 0x90],
            expected: None,
        };
        let err = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"1234".to_vec()),
                upright: false,
            }],
            std::slice::from_ref(&colliding),
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("byte-range collision"));

        // With allow_overlap = true and ReplacementsFirst, the code mod overwrites the tail.
        let allowed = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"1234".to_vec()),
                upright: false,
            }],
            &[colliding],
            BatchOrder::ReplacementsFirst,
            true,
            &ReplaceOptions::default(),
        )
        .unwrap();
        assert_eq!(&allowed.rom[0x0200..0x0204], &[b'1', b'2', 0x90, 0x90]);
    }

    #[test]
    fn batch_spec_hunks_and_name_aliases_and_empty_wrapped_error() {
        let spec_json = serde_json::json!({
            "hunks": [
                {
                    "name": "raw_alias_hunk",
                    "offset": "0x0100",
                    "bytes": "90 90"
                },
                {
                    "name": "patch_alias_hunk",
                    "patch": "mod.bps"
                }
            ]
        });
        let spec: BatchSpec = serde_json::from_value(spec_json).unwrap();
        match spec {
            BatchSpec::Wrapped {
                replacements,
                code_mods,
                ..
            } => {
                assert!(replacements.is_empty());
                assert_eq!(code_mods.len(), 2);
                match &code_mods[0] {
                    CodeModSpec::Raw { label, bytes, .. } => {
                        assert_eq!(label.as_deref(), Some("raw_alias_hunk"));
                        assert_eq!(bytes, &[0x90, 0x90]);
                    }
                    other => panic!("expected Raw, got {other:?}"),
                }
                match &code_mods[1] {
                    CodeModSpec::Patch { label, patch } => {
                        assert_eq!(label.as_deref(), Some("patch_alias_hunk"));
                        assert_eq!(patch, "mod.bps");
                    }
                    other => panic!("expected Patch, got {other:?}"),
                }
            }
            other => panic!("expected Wrapped, got {other:?}"),
        }

        // Wrapped manifest with unrecognized top-level key or empty lists fails clearly.
        let err_unknown = serde_json::from_value::<BatchSpec>(serde_json::json!({
            "typo_key": [{ "offset": "0x0100", "bytes": "90" }]
        }))
        .unwrap_err();
        assert!(
            err_unknown
                .to_string()
                .contains("neither replacements nor code_mods"),
            "unexpected error: {err_unknown}"
        );

        let err_empty = serde_json::from_value::<BatchSpec>(serde_json::json!({})).unwrap_err();
        assert!(
            err_empty
                .to_string()
                .contains("neither replacements nor code_mods"),
            "unexpected error: {err_empty}"
        );
    }

    #[test]
    fn padding_tail_overlap_is_rejected() {
        let mut rom = vec![0x00u8; ws_rom::MIN_ROM_SIZE];
        // Asset at 0x0300..0x0308 with pad byte 0xFF; replacement writes 4 bytes + 4 pad bytes.
        rom[0x0300..0x0308].copy_from_slice(b"ABCDEFGH");
        fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);
        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "padded_blob",
                "kind": "other",
                "offset": 0x0300,
                "length": 4,
                "reserved_capacity": 8,
                "codec": "raw",
                "format": { "pad": 255 }
            }]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let cm = Charmaps::default();

        // Code mod targets 0x0305..0x0307, which is strictly inside the padded tail (0x0304..0x0308).
        let tail_mod = CodeMod::Raw {
            label: "tail_hit".into(),
            offset: 0x0305,
            bytes: vec![0x90, 0x90],
            expected: None,
        };
        let err = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "padded_blob".into(),
                input: ReplaceInput::Bytes(b"WXYZ".to_vec()),
                upright: false,
            }],
            &[tail_mod],
            BatchOrder::ReplacementsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("byte-range collision"),
            "expected collision error, got: {err}"
        );
    }

    #[test]
    fn bps_under_replacements_first_multi_bps_and_checksum_footer_exclusion() {
        let (rom, map) = synthetic_rom_and_map(0x0200, b"ABCD");
        let cm = Charmaps::default();

        // First BPS patch against clean base ROM modifying 0x0180..0x0184 + updated footer checksum.
        let mut target_a = rom.clone();
        target_a[0x0180..0x0184].copy_from_slice(&[0xB8, 0x34, 0x12, 0x90]);
        fix_checksum(&mut target_a).unwrap();
        let bps_a = ws_patch::bps::BpsPatch::create(&rom, &target_a, None);

        // Second BPS patch ALSO against clean base ROM modifying 0x0190..0x0192 + updated footer checksum.
        let mut target_b = rom.clone();
        target_b[0x0190..0x0192].copy_from_slice(&[0xEB, 0xFE]);
        fix_checksum(&mut target_b).unwrap();
        let bps_b = ws_patch::bps::BpsPatch::create(&rom, &target_b, None);

        let out = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"1234".to_vec()),
                upright: false,
            }],
            &[
                CodeMod::Patch {
                    label: "bps_a".into(),
                    patch_bytes: bps_a.clone(),
                },
                CodeMod::Patch {
                    label: "bps_b".into(),
                    patch_bytes: bps_b,
                },
            ],
            BatchOrder::ReplacementsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap();

        assert_eq!(&out.rom[0x0180..0x0184], &[0xB8, 0x34, 0x12, 0x90]);
        assert_eq!(&out.rom[0x0190..0x0192], &[0xEB, 0xFE]);
        assert_eq!(&out.rom[0x0200..0x0204], b"1234");

        // Final 2 checksum bytes must be excluded from Patch spans and bytes_written.
        let checksum_start = out.rom.len() - 2;
        assert_eq!(out.code_mods_applied[0].spans, vec![(0x0180, 0x0184)]);
        assert_eq!(out.code_mods_applied[0].bytes_written, 4);
        assert_eq!(out.code_mods_applied[1].spans, vec![(0x0190, 0x0192)]);
        assert_eq!(out.code_mods_applied[1].bytes_written, 2);
        for rep in &out.code_mods_applied {
            assert!(rep.spans.iter().all(|&(_, e)| e <= checksum_start));
        }

        // Footer checksum is recomputed over the final combined ROM.
        let expected_sum = formatkit_core::checksum::sum_bytes_u16(&out.rom[..checksum_start], 0);
        assert_eq!(out.checksum, expected_sum);
        assert_eq!(
            u16::from_le_bytes([out.rom[checksum_start], out.rom[checksum_start + 1]]),
            expected_sum
        );

        // Direct BPS apply (CodeModsFirst) also excludes the final 2 checksum bytes.
        let direct = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[],
            &[CodeMod::Patch {
                label: "bps_a_direct".into(),
                patch_bytes: bps_a.clone(),
            }],
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap();
        assert_eq!(direct.code_mods_applied[0].spans, vec![(0x0180, 0x0184)]);
        assert_eq!(direct.code_mods_applied[0].bytes_written, 4);

        // Colliding second BPS patch under ReplacementsFirst is rejected when allow_overlap = false.
        let mut target_overlap = rom.clone();
        target_overlap[0x0201..0x0203].copy_from_slice(&[0xAA, 0xBB]);
        fix_checksum(&mut target_overlap).unwrap();
        let bps_overlap = ws_patch::bps::BpsPatch::create(&rom, &target_overlap, None);
        let err = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[BatchReplacement {
                id: "blob_a".into(),
                input: ReplaceInput::Bytes(b"1234".to_vec()),
                upright: false,
            }],
            &[CodeMod::Patch {
                label: "bps_overlap".into(),
                patch_bytes: bps_overlap,
            }],
            BatchOrder::ReplacementsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("byte-range collision"),
            "expected collision error, got: {err}"
        );

        // Colliding multi-BPS (two BPS patches touching the same range) is also rejected.
        let mut target_a2 = rom.clone();
        target_a2[0x0182..0x0186].copy_from_slice(&[0xCC, 0xDD, 0xEE, 0xFF]);
        fix_checksum(&mut target_a2).unwrap();
        let bps_a2 = ws_patch::bps::BpsPatch::create(&rom, &target_a2, None);
        let err_multi = replace_batch_with_code_mods(
            &map,
            &cm,
            &rom,
            &[],
            &[
                CodeMod::Patch {
                    label: "bps_a".into(),
                    patch_bytes: bps_a,
                },
                CodeMod::Patch {
                    label: "bps_a2".into(),
                    patch_bytes: bps_a2,
                },
            ],
            BatchOrder::CodeModsFirst,
            false,
            &ReplaceOptions::default(),
        )
        .unwrap_err();
        assert!(
            err_multi.to_string().contains("byte-range collision"),
            "expected multi-BPS collision error, got: {err_multi}"
        );
    }
}
