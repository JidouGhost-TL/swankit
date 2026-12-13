//! Per-ROM asset maps (`swankit-asset-map/1`): a JSON table of located assets
//! (offset, stored length, codec, format, relations, references, evidence)
//! read against one ROM image identified by SHA-256.
//!
//! The crate composes the owner crates: tile and palette grammars from
//! `ws-gfx`, codecs from `ws-compress`, character maps and fonts from
//! `ws-text`, PCM from `ws-sound`, IPS from `ws-patch`, footer and banking
//! rules from `ws-rom`. It adds placement policy only: checked ranges,
//! declared overlaps, reference arithmetic, in-place replacement and
//! relocation into declared free space.
#![forbid(unsafe_code)]

mod data;
mod extract;
pub mod fixed_table;
mod font;
pub mod formatkit;
mod gfx;
pub mod map;
pub mod parameters;
mod refs;
mod replace;
pub mod schema_data;
pub mod script_sjis;
pub mod strings;
mod text;
mod verify;

pub use data::{decode_asset, encode_payload, stored_range, Stored};
pub use extract::{
    codec_audio_sample_rate, extract, extract_audio_wav, extract_with, is_audio_codec, render_font,
    render_font_with_options, ExtractOptions, ExtractedFile, Extraction,
};
pub use formatkit::{
    formatkit_v1_to_asset_map, shannon_entropy, to_formatkit_v1, to_formatkit_v1_unverified,
    to_formatkit_v1_with_charmaps, update_formatkit_v1_after_replace, AssetMapValue,
    FormatkitAssetMapV1, FormatkitEndian, FormatkitEntry, FormatkitFingerprint, FormatkitFreeSpace,
    FormatkitMapping, FormatkitMappingKind, FormatkitMedia, FormatkitMediaKind,
    FormatkitOpaqueClass, FormatkitReference, FormatkitStatus, LoadedAssetMap, MappingKind,
    StringOrVec, FORMATKIT_SCHEMA, FORMATKIT_SCHEMA_VERSION,
};
pub use gfx::{
    grayscale_rgba, is_vertical_rom, palette_colors, parse_palette_override, parse_tile_order,
    render_palette_swatch, render_palette_swatch_cols, render_palette_swatch_for, render_screen,
    render_sprites, render_tilemap, render_tilemap_composite, render_tilemap_with_options,
    render_tiles, render_tiles_arranged, render_tiles_with_options, rotate_ccw_90, rotate_cw_90,
    tile_usage, tile_usage_with, unrender_tilemap, unrender_tiles, TileArrangeOptions, TileCellPos,
    TilePixelFormat, TileSheet, TileUsageEntry, TileUsageReport, TilemapCompositeParams,
    TilemapRenderOptions,
};
pub use map::{AssetMap, Kind, SCHEMA};
pub use refs::{encode_reference, read_reference, references_for, ResolvedReference};
pub use replace::{
    apply_code_mods, fix_checksum, parse_hex_bytes, replace, replace_batch_with,
    replace_batch_with_code_mods, replace_with, BatchOrder, BatchReplaceEntry, BatchReplaceOutcome,
    BatchReplacement, BatchSpec, BatchSpecEntry, CodeMod, CodeModReport, CodeModSpec, ReplaceInput,
    ReplaceOptions, ReplaceOutcome, Replacement,
};
pub use schema_data::{
    decode_schema_json, is_schema_data, parse_schema, patch_schema_json, verify_schema_data,
};
pub use script_sjis::{
    decode_script_sjis, encode_script_sjis, is_script_sjis, ScriptSjisParams, DEFAULT_MIN_RUN,
    MAX_SCRIPT_BYTES,
};
pub use strings::{
    export_strings, export_strings_with, export_strings_with_terminator, is_strings_document,
    parse_strings_document, parse_terminator_hex, StringRecord, StringsDocument, StringsMode,
    StringsPad, StringsPointerTable, STRINGS_SCHEMA,
};
pub use text::Charmaps;
pub use verify::{verify, Finding, VerifyReport};

use formatkit_core::{Error, Result};
use sha2::{Digest, Sha256};

pub(crate) fn malformed(message: impl Into<String>) -> Error {
    Error::Malformed(message.into())
}

/// Lower-case hexadecimal SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Refuse a ROM whose identity differs from the map's.
pub fn check_identity(map: &AssetMap, rom: &[u8]) -> Result<()> {
    check_rom_identity(&map.rom, rom)
}

pub(crate) fn check_rom_identity(identity: &map::RomIdentity, rom: &[u8]) -> Result<()> {
    let size = identity.size.usize()?;
    if rom.len() != size {
        return Err(malformed(format!(
            "ROM is {} bytes; the map describes {} bytes",
            rom.len(),
            size
        )));
    }
    let actual = sha256_hex(rom);
    if !actual.eq_ignore_ascii_case(&identity.sha256) {
        return Err(malformed(format!(
            "ROM SHA-256 {actual} differs from the map's {}",
            identity.sha256
        )));
    }
    Ok(())
}
