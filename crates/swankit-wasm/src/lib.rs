//! WebAssembly bindings for Swankit WonderSwan ROM, asset-map, save-data,
//! and IPS patch operations. All processing runs locally on caller-supplied
//! byte buffers with zero network or filesystem access.
#![forbid(unsafe_code)]

use formatkit_core::{Error, Image};
use js_sys::{Object, Reflect, Uint8Array};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use ws_assets::formatkit::format_id_for;
use ws_assets::map::{Asset, AssetMap, Kind};
use ws_assets::{
    decode_asset, extract_audio_wav, grayscale_rgba, is_audio_codec, palette_colors,
    parse_tile_order, render_font_with_options, render_palette_swatch_for, render_sprites,
    render_tilemap, render_tilemap_composite as render_tilemap_composite_image,
    render_tilemap_with_options, render_tiles_arranged, render_tiles_with_options, replace,
    sha256_hex, Charmaps, LoadedAssetMap, ReplaceInput, Replacement, TileArrangeOptions,
    TilePixelFormat, TilemapCompositeParams, TilemapRenderOptions,
};
use ws_patch::{ApplyOptions, Patch};
use ws_rom::{publisher_name, Orientation, RomFacts};
use ws_saves::{DecodeContext, Format as SaveFormat};
use ws_sound::preview::{
    discover_rom_sound, render_rom_track_wav, render_rom_track_wav_with_options,
};

const DEFAULT_PCM_SAMPLE_RATE: u32 = 12_000;
/// Maximum RGBA image buffer allowed in WASM preview/composite rendering (16 MiB).
const MAX_WASM_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum ROM buffer size accepted by WASM sound discovery and synthesis (64 MiB).
const MAX_WASM_ROM_BYTES: usize = 64 * 1024 * 1024;
/// Maximum width or height in tiles for composite tilemap / sheet overrides (128 * 8 = 1024 px).
const MAX_TILES_DIM: u32 = 128;

/// Internal preview representation converted to a JS object at the WASM boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewOutput {
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Wav {
        sample_rate: u32,
        wav: Vec<u8>,
    },
    Bytes {
        data: Vec<u8>,
        format_id: String,
    },
    Text {
        text: String,
    },
    Json {
        schema_id: String,
        json: String,
        format_id: String,
    },
}

/// Internal replacement output converted to a JS object at the WASM boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceDiffOutput {
    pub patched_rom: Vec<u8>,
    pub ips_patch: Vec<u8>,
}

/// Internal typed-replacement output converted to a JS object at the WASM boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceWithKindOutput {
    pub patched_rom: Vec<u8>,
    pub ips_patch: Vec<u8>,
    pub updated_map_json: String,
}

#[derive(Debug, Serialize)]
struct RomIdentityJson {
    sha256: String,
    size: usize,
    size_pow2: bool,
    publisher_id: u8,
    publisher: Option<&'static str>,
    mapper_code: u8,
    mapper: String,
    save_code: u8,
    save_type: String,
    save_bytes: Option<u32>,
    color: bool,
    system: &'static str,
    orientation: &'static str,
    game_id: u8,
    version: u8,
    rom_size_code: u8,
    declared_rom_bytes: Option<usize>,
    declared_size_matches: bool,
    bus_width: u8,
    rom_speed_cycles: u8,
    reset_segment: u16,
    reset_offset: u16,
    reset_linear: u32,
    checksum_footer: u16,
    checksum_computed: u16,
    checksum_ok: bool,
}

struct ParsedMapBundle {
    loaded: LoadedAssetMap,
    asset_map: AssetMap,
    charmaps: Charmaps,
}

struct CachedMap {
    len: usize,
    hash: u64,
    json: String,
    bundle: Rc<ParsedMapBundle>,
}

struct CachedRomHash {
    len: usize,
    fast_hash: (u64, u64),
    sha256: String,
}

thread_local! {
    static LAST_PARSED_MAP: RefCell<Option<CachedMap>> = const { RefCell::new(None) };
    static LAST_ROM_HASH: RefCell<Option<CachedRomHash>> = const { RefCell::new(None) };
}

fn fast_hash_128(bytes: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        h1 = (h1 ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2.rotate_left(13) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    for &b in chunks.remainder() {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2.rotate_left(7) ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    (h1, h2)
}

fn load_map_and_charmaps(map_json: &str) -> Result<Rc<ParsedMapBundle>, String> {
    let len = map_json.len();
    let (hash, _) = fast_hash_128(map_json.as_bytes());
    if let Some(hit) = LAST_PARSED_MAP.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|c| c.len == len && c.hash == hash && c.json == map_json)
            .map(|c| Rc::clone(&c.bundle))
    }) {
        return Ok(hit);
    }

    let loaded = LoadedAssetMap::from_json(map_json.as_bytes()).map_err(|e| e.to_string())?;
    let asset_map = loaded.to_asset_map().map_err(|e| e.to_string())?;
    let charmaps = Charmaps::load(&asset_map, |path| {
        Err(Error::Malformed(format!(
            "external charmap file {path:?} is not available in WebAssembly; use inline or builtin charmaps"
        )))
    })
    .map_err(|e| e.to_string())?;
    let bundle = Rc::new(ParsedMapBundle {
        loaded,
        asset_map,
        charmaps,
    });
    LAST_PARSED_MAP.with(|cell| {
        *cell.borrow_mut() = Some(CachedMap {
            len,
            hash,
            json: map_json.to_owned(),
            bundle: Rc::clone(&bundle),
        });
    });
    Ok(bundle)
}

fn check_identity_cached(map: &AssetMap, rom: &[u8]) -> Result<(), String> {
    let size = map.rom.size.usize().map_err(|e| e.to_string())?;
    if rom.len() != size {
        return Err(format!(
            "ROM is {} bytes; the map describes {size} bytes",
            rom.len()
        ));
    }
    let fast_hash = fast_hash_128(rom);
    let actual = LAST_ROM_HASH.with(|cell| {
        if let Some(cached) = cell.borrow().as_ref() {
            if cached.len == rom.len() && cached.fast_hash == fast_hash {
                return cached.sha256.clone();
            }
        }
        let computed = sha256_hex(rom);
        *cell.borrow_mut() = Some(CachedRomHash {
            len: rom.len(),
            fast_hash,
            sha256: computed.clone(),
        });
        computed
    });
    if !actual.eq_ignore_ascii_case(&map.rom.sha256) {
        return Err(format!(
            "ROM SHA-256 {actual} differs from the map's {}",
            map.rom.sha256
        ));
    }
    Ok(())
}

fn format_save_title(id: &str) -> String {
    id.replace('_', " ")
}

/// Pure-Rust core implementation of [`identify_rom`].
pub fn identify_rom_impl(rom: &[u8]) -> Result<String, String> {
    let facts = RomFacts::parse(rom).map_err(|e| e.to_string())?;
    let h = facts.header;
    let info = RomIdentityJson {
        sha256: sha256_hex(rom),
        size: rom.len(),
        size_pow2: facts.geometry.is_power_of_two(),
        publisher_id: h.publisher_id,
        publisher: publisher_name(h.publisher_id),
        mapper_code: h.mapper_code,
        mapper: format!("{:?}", h.mapper()),
        save_code: h.save_code,
        save_type: format!("{:?}", h.save()),
        save_bytes: if h.save_code == 1 {
            Some(32_768)
        } else {
            h.save().bytes()
        },
        color: h.color(),
        system: if h.color() { "color" } else { "mono" },
        orientation: match h.orientation() {
            Orientation::Horizontal => "horizontal",
            Orientation::Vertical => "vertical",
        },
        game_id: h.game_id,
        version: h.version,
        rom_size_code: h.rom_size_code,
        declared_rom_bytes: h.declared_rom_size(),
        declared_size_matches: facts.declared_size_matches(),
        bus_width: h.bus_width(),
        rom_speed_cycles: h.rom_speed_cycles(),
        reset_segment: h.reset_segment,
        reset_offset: h.reset_offset,
        reset_linear: h.reset_linear(),
        checksum_footer: h.checksum,
        checksum_computed: facts.checksum_computed,
        checksum_ok: facts.checksum_ok(),
    };
    serde_json::to_string(&info).map_err(|e| e.to_string())
}

/// Pure-Rust core implementation of [`verify_asset_map`].
pub fn verify_asset_map_impl(rom: &[u8], map_json: &str) -> Result<String, String> {
    let bundle = load_map_and_charmaps(map_json)?;
    let loaded = &bundle.loaded;
    let asset_map = &bundle.asset_map;
    let charmaps = &bundle.charmaps;
    let report = loaded.verify(charmaps, rom).map_err(|e| e.to_string())?;

    let mut errors_by_id: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for finding in &report.errors {
        errors_by_id
            .entry(finding.id.as_str())
            .or_default()
            .push(finding.message.as_str());
    }

    let entries: Vec<Value> = match &loaded {
        LoadedAssetMap::FormatkitV1(doc) => doc
            .entries
            .iter()
            .map(|e| {
                let errs = errors_by_id.get(e.id.as_str()).cloned().unwrap_or_default();
                json!({
                    "id": e.id,
                    "offset": e.offset,
                    "size": e.size,
                    "status": e.status.as_str(),
                    "format_id": e.format_id,
                    "ok": errs.is_empty(),
                    "errors": errs,
                })
            })
            .collect(),
        LoadedAssetMap::SwankitV1(_) => asset_map
            .assets
            .iter()
            .map(|a| {
                let errs = errors_by_id.get(a.id.as_str()).cloned().unwrap_or_default();
                json!({
                    "id": a.id,
                    "offset": a.offset.0,
                    "size": a.length.map(|n| n.0),
                    "kind": a.kind.name(),
                    "format_id": format_id_for(a),
                    "ok": errs.is_empty(),
                    "errors": errs,
                })
            })
            .collect(),
    };

    let summary = json!({
        "ok": report.ok(),
        "schema": loaded.schema(),
        "assets": report.assets,
        "references": report.references,
        "mapped_bytes": report.mapped_bytes,
        "free_bytes": report.free_bytes,
        "rom_bytes": report.rom_bytes,
        "coverage": report.coverage(),
        "error_count": report.errors.len(),
        "errors": report.errors,
        "by_kind": report.by_kind,
        "by_confidence": report.by_confidence,
        "entries": entries,
    });
    serde_json::to_string(&summary).map_err(|e| e.to_string())
}

/// Pure-Rust core implementation of [`preview_asset`].
pub fn preview_asset_impl(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    palette_override: Option<&[u8]>,
    tiles_per_row: Option<u32>,
    sample_rate: Option<u32>,
) -> Result<PreviewOutput, String> {
    let bundle = load_map_and_charmaps(map_json)?;
    let loaded = &bundle.loaded;
    let asset_map = &bundle.asset_map;
    let charmaps = &bundle.charmaps;
    check_identity_cached(asset_map, rom)?;

    let asset = match asset_map.asset(entry_id) {
        Ok(asset) => asset,
        Err(err) => {
            if let LoadedAssetMap::FormatkitV1(doc) = &loaded {
                if let Some(entry) = doc.entries.iter().find(|e| e.id == entry_id) {
                    let start = entry
                        .offset
                        .and_then(|o| usize::try_from(o).ok())
                        .ok_or_else(|| format!("{entry_id}: entry has no valid offset"))?;
                    let size = usize::try_from(entry.size)
                        .map_err(|_| format!("{entry_id}: entry size overflows usize"))?;
                    let end = start
                        .checked_add(size)
                        .filter(|&end| end <= rom.len())
                        .ok_or_else(|| format!("{entry_id}: entry range exceeds ROM length"))?;
                    return Ok(PreviewOutput::Bytes {
                        data: rom[start..end].to_vec(),
                        format_id: entry
                            .format_id
                            .clone()
                            .unwrap_or_else(|| "ws.data.raw".to_owned()),
                    });
                }
            }
            return Err(err.to_string());
        }
    };

    let stored = decode_asset(asset_map, charmaps, rom, entry_id).map_err(|e| e.to_string())?;
    let format_id = format_id_for(asset);

    if asset.kind == Kind::Pcm || is_audio_codec(asset.codec) || asset.is_packed_pcm_effect() {
        let (rate, wav) = extract_audio_wav(
            asset,
            rom,
            stored.offset,
            &stored.decoded,
            sample_rate,
            Some(DEFAULT_PCM_SAMPLE_RATE),
        )
        .map_err(|e| e.to_string())?;
        return Ok(PreviewOutput::Wav {
            sample_rate: rate,
            wav,
        });
    }

    match asset.kind {
        Kind::Tiles => {
            let img = render_tiles_with_options(
                asset_map,
                charmaps,
                rom,
                asset,
                &stored.decoded,
                palette_override,
                tiles_per_row,
            )
            .map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Image {
                width: img.width,
                height: img.height,
                rgba: img.rgba,
            })
        }
        Kind::Tilemap if !asset.relations.tiles.is_empty() => {
            let img =
                render_tilemap(asset_map, charmaps, rom, entry_id).map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Image {
                width: img.width,
                height: img.height,
                rgba: img.rgba,
            })
        }
        Kind::SpriteTable if !asset.relations.tiles.is_empty() => {
            let img =
                render_sprites(asset_map, charmaps, rom, entry_id).map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Image {
                width: img.width,
                height: img.height,
                rgba: img.rgba,
            })
        }
        Kind::Palette => {
            let set =
                palette_colors(asset_map, charmaps, rom, &[entry_id]).map_err(|e| e.to_string())?;
            let img = render_palette_swatch_for(asset, &set).map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Image {
                width: img.width,
                height: img.height,
                rgba: img.rgba,
            })
        }
        Kind::Font => {
            let img = render_font_with_options(
                asset_map,
                charmaps,
                rom,
                asset,
                &stored.decoded,
                palette_override,
                tiles_per_row,
            )
            .map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Image {
                width: img.width,
                height: img.height,
                rgba: img.rgba,
            })
        }
        Kind::Text => {
            let decoded = charmaps
                .decode(asset, &stored.decoded)
                .map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Text { text: decoded.text })
        }
        Kind::DataTable if ws_assets::is_schema_data(asset) => {
            let (schema_id, val, _claimed_bytes) =
                ws_assets::decode_schema_json(asset, &stored.decoded).map_err(|e| e.to_string())?;
            let json = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
            Ok(PreviewOutput::Json {
                schema_id,
                json,
                format_id,
            })
        }
        _ => Ok(PreviewOutput::Bytes {
            data: stored.decoded,
            format_id,
        }),
    }
}

/// Pure-Rust core implementation of [`replace_asset_and_diff`].
pub fn replace_asset_and_diff_impl(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    new_bytes: &[u8],
) -> Result<ReplaceDiffOutput, String> {
    let bundle = load_map_and_charmaps(map_json)?;
    let asset_map = &bundle.asset_map;
    let charmaps = &bundle.charmaps;
    let replacement = Replacement {
        id: entry_id.to_owned(),
        input: ReplaceInput::Bytes(new_bytes.to_vec()),
    };
    let outcome = replace(asset_map, charmaps, rom, &replacement).map_err(|e| e.to_string())?;
    let ips_patch = ws_patch::create(rom, &outcome.rom).map_err(|e| e.to_string())?;
    Ok(ReplaceDiffOutput {
        patched_rom: outcome.rom,
        ips_patch,
    })
}

/// Pure-Rust core implementation of [`replace_asset_with_kind`].
pub fn replace_asset_with_kind_impl(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    input_kind: &str,
    new_bytes: &[u8],
) -> Result<ReplaceWithKindOutput, String> {
    let bundle = load_map_and_charmaps(map_json)?;
    let asset_map = &bundle.asset_map;
    let charmaps = &bundle.charmaps;
    let input = match input_kind {
        "bytes" => ReplaceInput::Bytes(new_bytes.to_vec()),
        "text" => {
            let text = std::str::from_utf8(new_bytes)
                .map_err(|e| format!("replacement text is not valid UTF-8: {e}"))?;
            ReplaceInput::Text(text.to_owned())
        }
        "png" => {
            let max_pixels = (MAX_WASM_IMAGE_BYTES / 4) as u64;
            let img = formatkit_image::decode_png_rgba(new_bytes, max_pixels)
                .map_err(|e| format!("replacement PNG could not be decoded: {e}"))?;
            ReplaceInput::Image(img)
        }
        "json" => {
            let val: Value = serde_json::from_slice(new_bytes)
                .map_err(|e| format!("replacement JSON could not be parsed: {e}"))?;
            ReplaceInput::Json(val)
        }
        other => {
            return Err(format!(
                "unsupported input_kind {other:?}; expected \"bytes\", \"text\", \"png\", or \"json\""
            ));
        }
    };
    let replacement = Replacement {
        id: entry_id.to_owned(),
        input,
    };
    let outcome = replace(asset_map, charmaps, rom, &replacement).map_err(|e| e.to_string())?;
    let ips_patch = ws_patch::create(rom, &outcome.rom).map_err(|e| e.to_string())?;
    let updated_map_json = match &bundle.loaded {
        LoadedAssetMap::FormatkitV1(orig_doc) => {
            let fk = ws_assets::update_formatkit_v1_after_replace(
                orig_doc,
                asset_map,
                &outcome.map,
                charmaps,
                rom,
                &outcome.rom,
                entry_id,
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_string(&fk).map_err(|e| e.to_string())?
        }
        LoadedAssetMap::SwankitV1(_) => {
            serde_json::to_string(&outcome.map).map_err(|e| e.to_string())?
        }
    };
    Ok(ReplaceWithKindOutput {
        patched_rom: outcome.rom,
        ips_patch,
        updated_map_json,
    })
}

/// Internal code-mod batch output converted to a JS object at the WASM boundary.
#[derive(Debug, Clone)]
pub struct ApplyCodeModsOutput {
    pub patched_rom: Vec<u8>,
    pub ips_patch: Vec<u8>,
    pub checksum: u16,
    pub sha256: String,
    pub code_mods_applied: Vec<ws_assets::CodeModReport>,
}

/// Pure-Rust core implementation of [`apply_ips`].
pub fn apply_ips_impl(rom: &[u8], ips: &[u8]) -> Result<Vec<u8>, String> {
    let patch = Patch::parse(ips).map_err(|e| e.to_string())?;
    patch
        .apply(
            rom,
            ApplyOptions::default(),
            ws_patch::DEFAULT_MAX_OUTPUT_SIZE,
        )
        .map_err(|e| e.to_string())
}

/// Pure-Rust core implementation of [`apply_patch`] (auto-detects IPS or BPS1).
pub fn apply_patch_impl(rom: &[u8], patch_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if rom.len() > MAX_WASM_ROM_BYTES {
        return Err(format!(
            "ROM exceeds maximum size ({MAX_WASM_ROM_BYTES} bytes)"
        ));
    }
    match ws_patch::PatchFormat::detect(patch_bytes) {
        Some(ws_patch::PatchFormat::Ips) => apply_ips_impl(rom, patch_bytes),
        Some(ws_patch::PatchFormat::Bps) => {
            let patch = ws_patch::bps::BpsPatch::parse(patch_bytes).map_err(|e| e.to_string())?;
            patch
                .apply(rom, MAX_WASM_ROM_BYTES)
                .map_err(|e| e.to_string())
        }
        _ => Err("unrecognized patch format (expected IPS or BPS1)".into()),
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WasmCodeModsInput {
    List(Vec<ws_assets::CodeModSpec>),
    Wrapped {
        #[serde(default, alias = "patches", alias = "hunks")]
        code_mods: Vec<ws_assets::CodeModSpec>,
    },
}

/// Pure-Rust core implementation of [`apply_code_mods`].
///
/// Accepts a JSON array of raw byte hunks (or `{"code_mods": [...]}` / `{"patches": [...]}` /
/// `{"hunks": [...]}`), verifies optional `expected` bytes, applies all hunks in order, recomputes
/// the 16-bit WonderSwan footer checksum once, and returns the patched ROM + IPS diff.
pub fn apply_code_mods_impl(
    rom: &[u8],
    code_mods_json: &str,
) -> Result<ApplyCodeModsOutput, String> {
    if rom.len() > MAX_WASM_ROM_BYTES {
        return Err(format!(
            "ROM exceeds maximum size ({MAX_WASM_ROM_BYTES} bytes)"
        ));
    }
    let parsed: WasmCodeModsInput = serde_json::from_str(code_mods_json)
        .map_err(|e| format!("code_mods JSON could not be parsed: {e}"))?;
    let specs = match parsed {
        WasmCodeModsInput::List(list) => list,
        WasmCodeModsInput::Wrapped { code_mods } => {
            if code_mods.is_empty() {
                return Err("wrapped code_mods object specifies no code_mods \
                     (expected non-empty \"code_mods\", \"patches\", or \"hunks\" array)"
                    .into());
            }
            code_mods
        }
    };
    let mut mods = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.into_iter().enumerate() {
        match spec {
            ws_assets::CodeModSpec::Raw {
                label,
                offset,
                bytes,
                expected,
            } => {
                let offset = offset.usize().map_err(|e| e.to_string())?;
                mods.push(ws_assets::CodeMod::Raw {
                    label: label.unwrap_or_else(|| format!("code_mod[{idx}]")),
                    offset,
                    bytes,
                    expected,
                });
            }
            ws_assets::CodeModSpec::Patch { patch, .. } => {
                return Err(format!(
                    "external patch path {patch:?} cannot be read from WASM; call apply_patch(rom, bytes) directly"
                ));
            }
        }
    }
    let mut out = rom.to_vec();
    let code_mods_applied =
        ws_assets::apply_code_mods(&mut out, &mods).map_err(|e| e.to_string())?;
    let checksum = ws_assets::fix_checksum(&mut out).map_err(|e| e.to_string())?;
    let ips_patch = ws_patch::create(rom, &out).map_err(|e| e.to_string())?;
    let sha256 = sha256_hex(&out);
    Ok(ApplyCodeModsOutput {
        patched_rom: out,
        ips_patch,
        checksum,
        sha256,
        code_mods_applied,
    })
}

/// Pure-Rust core implementation of [`list_save_defs`].
pub fn list_save_defs_impl() -> Result<String, String> {
    let summaries = ws_saves::format_summaries();
    let items: Vec<Value> = summaries
        .iter()
        .map(|s| {
            let primary_media = s.media.first().map_or("unknown", |m| m.kind);
            let primary_size = s
                .media
                .first()
                .and_then(|m| m.sizes.first().copied())
                .unwrap_or(0);
            let all_sizes: Vec<u64> = s
                .media
                .iter()
                .flat_map(|m| m.sizes.iter().copied())
                .collect();
            let media_list: Vec<Value> = s
                .media
                .iter()
                .map(|m| json!({ "kind": m.kind, "sizes": m.sizes }))
                .collect();
            json!({
                "id": s.id,
                "title": format_save_title(s.id),
                "media": primary_media,
                "size": primary_size,
                "sizes": all_sizes,
                "media_list": media_list,
                "field_count": s.field_count,
            })
        })
        .collect();
    serde_json::to_string(&items).map_err(|e| e.to_string())
}

fn select_save_format(
    save: &[u8],
    title_id: Option<&str>,
    ctx: &DecodeContext,
) -> Result<(&'static SaveFormat, Vec<Value>), String> {
    if let Some(id) = title_id.filter(|s| !s.is_empty()) {
        let fmt = ws_saves::format(id).map_err(|e| e.to_string())?;
        return Ok((fmt, Vec::new()));
    }
    let mut matches: Vec<(&'static SaveFormat, ws_saves::ValidityEvidence)> = Vec::new();
    for summary in ws_saves::format_summaries() {
        if summary.accepts_primary_size(save.len()) {
            let f = ws_saves::format(summary.id).map_err(|e| e.to_string())?;
            if let Ok(Some(ev)) = f.recognize_with_context(save, "save.bin", ctx) {
                matches.push((f, ev));
            }
        }
    }
    if matches.is_empty() {
        return Err(
            "no matching save definition found for this image; specify title_id explicitly".into(),
        );
    }
    if matches.len() != 1 {
        return Err(format!(
            "save matches {} definitions; specify title_id explicitly: {}",
            matches.len(),
            matches
                .iter()
                .map(|(f, _)| f.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let candidates: Vec<Value> = matches
        .iter()
        .map(|(f, ev)| {
            json!({
                "id": f.id,
                "title": format_save_title(&f.id),
                "evidence": ev,
            })
        })
        .collect();
    Ok((matches[0].0, candidates))
}

/// Pure-Rust core implementation of [`inspect_save`].
pub fn inspect_save_impl(save: &[u8], title_id: Option<&str>) -> Result<String, String> {
    inspect_with_context(save, title_id, DecodeContext::default())
}

fn inspect_with_context(
    save: &[u8],
    title_id: Option<&str>,
    ctx: DecodeContext,
) -> Result<String, String> {
    let (fmt, candidates) = select_save_format(save, title_id, &ctx)?;
    if !fmt.accepts_size(save.len()) {
        return Err(format!(
            "save size {} bytes is not declared by definition {}",
            save.len(),
            fmt.id
        ));
    }

    let evidence = fmt
        .recognize_with_context(save, "save.bin", &ctx)
        .map_err(|e| e.to_string())?;
    let decoded = fmt
        .decode_with_context(save, "save.bin", &ctx)
        .map_err(|e| e.to_string())?;
    let checks = fmt
        .verify_with_context(save, "save.bin", &ctx)
        .map_err(|e| e.to_string())?;

    let raw_fields = fmt.definition()["fields"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let fields: Vec<Value> = fmt
        .fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let meta = raw_fields.get(index);
            let applicable = fmt.field_applies(index,save.len());
            let current_value = if applicable {
                field.read(save).ok()
            } else {
                None
            };
            let copy_group = fmt.copy_group_for_field(index).map(|g| g.name.as_str());
            json!({
                "index": index,
                "name": field.name,
                "medium": field.medium,
                "offset": field.offset,
                "size": field.size,
                "encoding": field.encoding,
                "type": meta.and_then(|m| m.get("type")).cloned().unwrap_or(Value::Null),
                "meaning": meta.and_then(|m| m.get("meaning")).cloned().unwrap_or(Value::Null),
                "confidence": meta.and_then(|m| m.get("confidence")).cloned().unwrap_or(Value::Null),
                "constraint": meta.and_then(|m| m.get("constraint")).cloned().unwrap_or(Value::Null),
                "array": meta.and_then(|m| m.get("array")).cloned().unwrap_or(Value::Null),
                "copy_group": copy_group,
                "applicable": applicable,
                "value": current_value,
            })
        })
        .collect();

    let copy_groups: Vec<Value> = fmt
        .copy_groups()
        .iter()
        .map(|g| {
            json!({
                "name": g.name,
                "fields": g.fields,
            })
        })
        .collect();

    let all_checks_true = checks
        .as_object()
        .is_some_and(|m| m.values().all(|v| v.as_bool() == Some(true)));
    let checks_ok = evidence.is_some() && all_checks_true;
    let repair_supported = fmt.repair_supported();

    let out = json!({
        "id": fmt.id,
        "title": format_save_title(&fmt.id),
        "size": save.len(),
        "valid": evidence.is_some(),
        "checks_ok": checks_ok,
        "repair_supported": repair_supported,
        "evidence": evidence,
        "checks": checks,
        "decoded": decoded,
        "copy_groups": copy_groups,
        "candidates": candidates,
        "fields": fields,
    });
    serde_json::to_string(&out).map_err(|e| e.to_string())
}

struct ParsedEdit {
    field_index: usize,
    value: Value,
    all_copies: Option<bool>,
}

fn resolve_field_index(fmt: &SaveFormat, name: &str) -> Result<usize, String> {
    if let Ok(idx) = name.parse::<usize>() {
        if idx < fmt.fields.len() {
            return Ok(idx);
        }
    }
    let matches: Vec<usize> = fmt
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.name == name)
        .map(|(i, _)| i)
        .collect();
    match matches.len() {
        0 => Err(format!("unknown save field {name:?}")),
        1 => Ok(matches[0]),
        _ => Err(format!(
            "ambiguous save field name {name:?}; specify numeric field index"
        )),
    }
}

fn is_scalar_save_field(field: &ws_saves::Field) -> bool {
    matches!(
        (field.size, field.encoding.as_str()),
        (1, "u8") | (2, "u16le") | (4, "u32le")
    )
}

fn parse_hex_bytes(s: &str) -> Result<Vec<u8>, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let has_delimiters = trimmed
        .chars()
        .any(|c| c.is_ascii_whitespace() || matches!(c, ',' | ':' | '-'));
    let mut out = Vec::new();
    if has_delimiters {
        for raw_tok in
            trimmed.split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | ':' | '-'))
        {
            if raw_tok.is_empty() {
                continue;
            }
            let tok = raw_tok
                .strip_prefix("0x")
                .or_else(|| raw_tok.strip_prefix("0X"))
                .unwrap_or(raw_tok);
            if tok.is_empty() || !tok.len().is_multiple_of(2) {
                return Err(format!("invalid hex byte token {raw_tok:?}"));
            }
            for chunk in tok.as_bytes().chunks_exact(2) {
                let pair = std::str::from_utf8(chunk)
                    .map_err(|_| format!("invalid hex byte token {raw_tok:?}"))?;
                let byte = u8::from_str_radix(pair, 16)
                    .map_err(|_| format!("invalid hex byte {pair:?}"))?;
                out.push(byte);
            }
        }
    } else {
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        if !hex.len().is_multiple_of(2) {
            return Err(format!(
                "hex string must have an even number of digits, got {} chars",
                hex.len()
            ));
        }
        for chunk in hex.as_bytes().chunks_exact(2) {
            let pair = std::str::from_utf8(chunk)
                .map_err(|_| format!("invalid hex string {trimmed:?}"))?;
            let byte =
                u8::from_str_radix(pair, 16).map_err(|_| format!("invalid hex byte {pair:?}"))?;
            out.push(byte);
        }
    }
    Ok(out)
}

fn normalize_edit_value(field: &ws_saves::Field, value: Value) -> Result<Value, String> {
    if !is_scalar_save_field(field) {
        if let Value::String(hex_str) = &value {
            let bytes = parse_hex_bytes(hex_str)?;
            return Ok(Value::Array(bytes.into_iter().map(Value::from).collect()));
        }
    }
    Ok(value)
}

fn parse_save_edits(fmt: &SaveFormat, edits_json: &str) -> Result<Vec<ParsedEdit>, String> {
    let root: Value =
        serde_json::from_str(edits_json).map_err(|e| format!("invalid edits_json: {e}"))?;
    match root {
        Value::Array(items) => {
            let mut edits = Vec::with_capacity(items.len());
            for item in items {
                let obj = item
                    .as_object()
                    .ok_or_else(|| "each edit entry must be a JSON object".to_owned())?;
                let field_index = if let Some(idx) = obj.get("index").and_then(Value::as_u64) {
                    usize::try_from(idx).map_err(|_| "field index overflow".to_owned())?
                } else if let Some(idx) = obj.get("field").and_then(Value::as_u64) {
                    usize::try_from(idx).map_err(|_| "field index overflow".to_owned())?
                } else if let Some(name) = obj
                    .get("name")
                    .or_else(|| obj.get("field"))
                    .and_then(Value::as_str)
                {
                    resolve_field_index(fmt, name)?
                } else {
                    return Err("edit entry must specify \"index\", \"field\", or \"name\"".into());
                };
                if field_index >= fmt.fields.len() {
                    return Err(format!("field index {field_index} out of range"));
                }
                let raw_value = obj
                    .get("value")
                    .cloned()
                    .ok_or_else(|| "edit entry missing \"value\"".to_owned())?;
                let value = normalize_edit_value(&fmt.fields[field_index], raw_value)?;
                let all_copies = obj.get("all_copies").and_then(Value::as_bool);
                edits.push(ParsedEdit {
                    field_index,
                    value,
                    all_copies,
                });
            }
            Ok(edits)
        }
        Value::Object(map) => {
            let mut edits = Vec::with_capacity(map.len());
            for (key, raw_value) in map {
                let field_index = resolve_field_index(fmt, &key)?;
                let value = normalize_edit_value(&fmt.fields[field_index], raw_value)?;
                edits.push(ParsedEdit {
                    field_index,
                    value,
                    all_copies: None,
                });
            }
            Ok(edits)
        }
        _ => {
            Err("edits_json must be a JSON array of edit objects or a field-to-value object".into())
        }
    }
}

/// Pure-Rust core implementation of [`edit_save`].
pub fn edit_save_impl(save: &[u8], title_id: &str, edits_json: &str) -> Result<Vec<u8>, String> {
    edit_with_context(save, title_id, edits_json, DecodeContext::default())
}

fn edit_with_context(
    save: &[u8],
    title_id: &str,
    edits_json: &str,
    ctx: DecodeContext,
) -> Result<Vec<u8>, String> {
    let fmt = ws_saves::format(title_id).map_err(|e| e.to_string())?;
    if !fmt.accepts_size(save.len()) {
        return Err(format!(
            "save size {} bytes is not declared by definition {}",
            save.len(),
            fmt.id
        ));
    }
    let edits = parse_save_edits(fmt, edits_json)?;

    // Match native ws-saves / swankit::save::require_usable_input: refuse field
    // edits on an image that has no usable record for this definition.
    if !edits.is_empty()
        && fmt
            .recognize_with_context(save, "save.bin", &ctx)
            .map_err(|e| e.to_string())?
            .is_none()
    {
        return Err(format!(
            "save image has no usable record for definition {}",
            fmt.id
        ));
    }

    let mut out = save.to_vec();

    for edit in &edits {
        let targets: Vec<usize> = match edit.all_copies {
            Some(false) => vec![edit.field_index],
            Some(true) | None => fmt
                .copy_group_for_field(edit.field_index)
                .map(|g| g.fields.clone())
                .unwrap_or_else(|| vec![edit.field_index]),
        };
        for target in &targets {
            fmt.validate_field_value(*target, &edit.value)
                .map_err(|e| e.to_string())?;
        }
        for target in targets {
            fmt.set_field(&mut out, target, &edit.value)
                .map_err(|e| e.to_string())?;
        }
    }

    if fmt.repair_supported() {
        fmt.fix_with_context(&mut out, "save.bin", &ctx)
            .map_err(|e| e.to_string())?;
    } else if edits.is_empty() {
        return Err(format!(
            "save definition {} does not support checksum repair",
            fmt.id
        ));
    }

    if !edits.is_empty()
        && !fmt
            .preserves_checksums(save, &out, &ctx)
            .map_err(|e| e.to_string())?
    {
        return Err("save edit invalidated a previously verified checksum".into());
    }
    // Post-edit / post-repair usability check matching native ws-saves.
    if fmt
        .recognize_with_context(&out, "save.bin", &ctx)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err("save has no usable record after edit/repair".into());
    }
    Ok(out)
}

fn set_prop(obj: &Object, key: &str, val: &JsValue) -> Result<(), JsValue> {
    Reflect::set(obj, &JsValue::from_str(key), val)?;
    Ok(())
}

/// Identify a WonderSwan ROM image and return its SHA-256 and parsed footer
/// metadata as a JSON string.
#[wasm_bindgen]
pub fn identify_rom(rom: &[u8]) -> Result<String, JsValue> {
    identify_rom_impl(rom).map_err(|e| JsValue::from_str(&e))
}

/// Verify a `formatkit.asset-map.v1` or `swankit-asset-map/1` JSON manifest
/// against a ROM image, returning a JSON summary with per-entry status.
#[wasm_bindgen]
pub fn verify_asset_map(rom: &[u8], map_json: &str) -> Result<String, JsValue> {
    verify_asset_map_impl(rom, map_json).map_err(|e| JsValue::from_str(&e))
}

/// Decode and preview a single mapped asset from a ROM image.
///
/// Returns a JS object discriminated by `kind`:
/// - `{ kind: "image", width, height, rgba: Uint8Array }`
/// - `{ kind: "wav", sample_rate, wav: Uint8Array }`
/// - `{ kind: "bytes", data: Uint8Array, format_id }`
/// - `{ kind: "text", text }`
/// - `{ kind: "json", schema_id, json, format_id }`
#[wasm_bindgen]
pub fn preview_asset(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    palette_override: Option<Vec<u8>>,
    tiles_per_row: Option<u32>,
    sample_rate: Option<u32>,
) -> Result<JsValue, JsValue> {
    let preview = preview_asset_impl(
        rom,
        map_json,
        entry_id,
        palette_override.as_deref(),
        tiles_per_row,
        sample_rate,
    )
    .map_err(|e| JsValue::from_str(&e))?;

    let obj = Object::new();
    match preview {
        PreviewOutput::Image {
            width,
            height,
            rgba,
        } => {
            set_prop(&obj, "kind", &JsValue::from_str("image"))?;
            set_prop(&obj, "width", &JsValue::from_f64(f64::from(width)))?;
            set_prop(&obj, "height", &JsValue::from_f64(f64::from(height)))?;
            set_prop(&obj, "rgba", &Uint8Array::from(rgba.as_slice()).into())?;
        }
        PreviewOutput::Wav { sample_rate, wav } => {
            set_prop(&obj, "kind", &JsValue::from_str("wav"))?;
            set_prop(
                &obj,
                "sample_rate",
                &JsValue::from_f64(f64::from(sample_rate)),
            )?;
            set_prop(&obj, "wav", &Uint8Array::from(wav.as_slice()).into())?;
        }
        PreviewOutput::Bytes { data, format_id } => {
            set_prop(&obj, "kind", &JsValue::from_str("bytes"))?;
            set_prop(&obj, "data", &Uint8Array::from(data.as_slice()).into())?;
            set_prop(&obj, "format_id", &JsValue::from_str(&format_id))?;
        }
        PreviewOutput::Text { text } => {
            set_prop(&obj, "kind", &JsValue::from_str("text"))?;
            set_prop(&obj, "text", &JsValue::from_str(&text))?;
        }
        PreviewOutput::Json {
            schema_id,
            json,
            format_id,
        } => {
            set_prop(&obj, "kind", &JsValue::from_str("json"))?;
            set_prop(&obj, "schema_id", &JsValue::from_str(&schema_id))?;
            set_prop(&obj, "json", &JsValue::from_str(&json))?;
            set_prop(&obj, "format_id", &JsValue::from_str(&format_id))?;
        }
    }
    Ok(obj.into())
}

/// Replace a mapped asset's decoded payload (recompressing if needed and
/// updating the ROM footer checksum) and return `{ patched_rom, ips_patch }`.
#[wasm_bindgen]
pub fn replace_asset_and_diff(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    new_bytes: &[u8],
) -> Result<JsValue, JsValue> {
    let out = replace_asset_and_diff_impl(rom, map_json, entry_id, new_bytes)
        .map_err(|e| JsValue::from_str(&e))?;
    let obj = Object::new();
    set_prop(
        &obj,
        "patched_rom",
        &Uint8Array::from(out.patched_rom.as_slice()).into(),
    )?;
    set_prop(
        &obj,
        "ips_patch",
        &Uint8Array::from(out.ips_patch.as_slice()).into(),
    )?;
    Ok(obj.into())
}

/// Replace a mapped asset with typed input (`"bytes"`, `"text"`, or `"png"`),
/// encoding tiles/text and recompressing as needed, updating the ROM footer
/// checksum, and returning `{ patched_rom, ips_patch, updated_map_json }`.
#[wasm_bindgen]
pub fn replace_asset_with_kind(
    rom: &[u8],
    map_json: &str,
    entry_id: &str,
    input_kind: &str,
    new_bytes: &[u8],
) -> Result<JsValue, JsValue> {
    let out = replace_asset_with_kind_impl(rom, map_json, entry_id, input_kind, new_bytes)
        .map_err(|e| JsValue::from_str(&e))?;
    let obj = Object::new();
    set_prop(
        &obj,
        "patched_rom",
        &Uint8Array::from(out.patched_rom.as_slice()).into(),
    )?;
    set_prop(
        &obj,
        "ips_patch",
        &Uint8Array::from(out.ips_patch.as_slice()).into(),
    )?;
    set_prop(
        &obj,
        "updated_map_json",
        &JsValue::from_str(&out.updated_map_json),
    )?;
    Ok(obj.into())
}

/// Apply an IPS patch to a ROM image and return the patched bytes.
#[wasm_bindgen]
pub fn apply_ips(rom: &[u8], ips: &[u8]) -> Result<Vec<u8>, JsValue> {
    apply_ips_impl(rom, ips).map_err(|e| JsValue::from_str(&e))
}

/// Apply an IPS or BPS1 patch (auto-detected by header) to a ROM image and return the patched bytes.
#[wasm_bindgen]
pub fn apply_patch(rom: &[u8], patch: &[u8]) -> Result<Vec<u8>, JsValue> {
    apply_patch_impl(rom, patch).map_err(|e| JsValue::from_str(&e))
}

/// Apply raw byte-hunk code mods from JSON, recompute the WonderSwan footer
/// checksum once, and return `{ patched_rom, ips_patch, checksum, sha256, code_mods_applied_json }`.
#[wasm_bindgen]
pub fn apply_code_mods(rom: &[u8], code_mods_json: &str) -> Result<JsValue, JsValue> {
    let out = apply_code_mods_impl(rom, code_mods_json).map_err(|e| JsValue::from_str(&e))?;
    let obj = Object::new();
    set_prop(
        &obj,
        "patched_rom",
        &Uint8Array::from(out.patched_rom.as_slice()),
    )?;
    set_prop(
        &obj,
        "ips_patch",
        &Uint8Array::from(out.ips_patch.as_slice()),
    )?;
    set_prop(
        &obj,
        "checksum",
        &JsValue::from_f64(f64::from(out.checksum)),
    )?;
    set_prop(&obj, "sha256", &JsValue::from_str(&out.sha256))?;
    let reports_json = serde_json::to_string(&out.code_mods_applied)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    set_prop(
        &obj,
        "code_mods_applied_json",
        &JsValue::from_str(&reports_json),
    )?;
    Ok(obj.into())
}

/// Return a JSON array describing all bundled WonderSwan save definitions.
#[wasm_bindgen]
pub fn list_save_defs() -> Result<String, JsValue> {
    list_save_defs_impl().map_err(|e| JsValue::from_str(&e))
}

/// Inspect a WonderSwan save image (auto-detecting its definition when
/// `title_id` is omitted) and return validity, decoded tree, and field metadata.
#[wasm_bindgen]
pub fn inspect_save(save: &[u8], title_id: Option<String>) -> Result<String, JsValue> {
    inspect_save_impl(save, title_id.as_deref()).map_err(|e| JsValue::from_str(&e))
}

/// Apply typed edits to a WonderSwan save image, synchronize any declared
/// `copy_groups`, repair checksums/mirrors, and return the patched save bytes.
#[wasm_bindgen]
pub fn edit_save(save: &[u8], title_id: &str, edits_json: &str) -> Result<Vec<u8>, JsValue> {
    edit_save_impl(save, title_id, edits_json).map_err(|e| JsValue::from_str(&e))
}

/// Inspect an image with caller-supplied tables and companion images.
#[wasm_bindgen]
pub fn inspect_save_with_context(
    save: &[u8],
    title_id: Option<String>,
    context_json: &str,
) -> Result<String, JsValue> {
    let ctx = DecodeContext::from_json(context_json.as_bytes())
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    inspect_with_context(save, title_id.as_deref(), ctx).map_err(|e| JsValue::from_str(&e))
}

/// Validate and repair an edit with the same context used for inspection.
#[wasm_bindgen]
pub fn edit_save_with_context(
    save: &[u8],
    title_id: &str,
    edits_json: &str,
    context_json: &str,
) -> Result<Vec<u8>, JsValue> {
    let ctx = DecodeContext::from_json(context_json.as_bytes())
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    edit_with_context(save, title_id, edits_json, ctx).map_err(|e| JsValue::from_str(&e))
}

// ---------------------------------------------------------------------------
// Sound discovery & synthesis (ws-sound)
// ---------------------------------------------------------------------------

/// Pure-Rust core implementation of [`discover_sound_tracks`].
pub fn discover_sound_tracks_impl(rom: &[u8]) -> Result<String, String> {
    if rom.len() > MAX_WASM_ROM_BYTES {
        return Err(format!(
            "ROM size {} exceeds maximum {} bytes",
            rom.len(),
            MAX_WASM_ROM_BYTES
        ));
    }
    let report = discover_rom_sound(rom).map_err(|e| e.to_string())?;
    serde_json::to_string(&report).map_err(|e| e.to_string())
}

/// Pure-Rust core implementation of [`render_sound_track_wav`].
pub fn render_sound_track_wav_impl(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>, String> {
    if rom.len() > MAX_WASM_ROM_BYTES {
        return Err(format!(
            "ROM size {} exceeds maximum {} bytes",
            rom.len(),
            MAX_WASM_ROM_BYTES
        ));
    }
    render_rom_track_wav(rom, track_index, max_seconds).map_err(|e| e.to_string())
}

/// Auto-detect a supported WonderSwan sound driver in `rom` and return JSON
/// `{ driver, driver_label, segment_file_offset, data_segment, tracks: [...] }`.
#[wasm_bindgen]
pub fn discover_sound_tracks(rom: &[u8]) -> Result<String, JsValue> {
    discover_sound_tracks_impl(rom).map_err(|e| JsValue::from_str(&e))
}

/// Synthesize a discovered sound track from `rom` to a 16-bit stereo 24 kHz
/// PCM WAV buffer (`max_seconds` clamped to `1.0..=180.0`, default `30.0`).
#[wasm_bindgen]
pub fn render_sound_track_wav(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>, JsValue> {
    render_sound_track_wav_impl(rom, track_index, max_seconds).map_err(|e| JsValue::from_str(&e))
}

/// Pure-Rust core implementation of [`render_sound_track_wav_with_options`].
pub fn render_sound_track_wav_with_options_impl(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
    fade_out_seconds: f32,
    channel_mask: u8,
) -> Result<Vec<u8>, String> {
    if rom.len() > MAX_WASM_ROM_BYTES {
        return Err(format!(
            "ROM size {} exceeds maximum {} bytes",
            rom.len(),
            MAX_WASM_ROM_BYTES
        ));
    }
    render_rom_track_wav_with_options(
        rom,
        track_index,
        max_seconds,
        fade_out_seconds,
        channel_mask,
    )
    .map_err(|e| e.to_string())
}

/// Synthesize a discovered sound track from `rom` with explicit fade-out
/// duration (in seconds, `0.0` = no fade) and 4-bit PSG channel enable mask
/// (`bit 0..=3` = Ch1..=Ch4, `0x0F` = all 4 channels enabled).
#[wasm_bindgen]
pub fn render_sound_track_wav_with_options(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
    fade_out_seconds: f32,
    channel_mask: u8,
) -> Result<Vec<u8>, JsValue> {
    render_sound_track_wav_with_options_impl(
        rom,
        track_index,
        max_seconds,
        fade_out_seconds,
        channel_mask,
    )
    .map_err(|e| JsValue::from_str(&e))
}

// ---------------------------------------------------------------------------
// Enhanced PNG asset preview & composite tilemap rendering
// ---------------------------------------------------------------------------

fn encode_rgba_png(image: &Image) -> Result<Vec<u8>, String> {
    let required = Image::rgba_len(image.width, image.height).map_err(|e| e.to_string())?;
    if image.width == 0
        || image.height == 0
        || image.rgba.len() != required
        || required > MAX_WASM_IMAGE_BYTES
    {
        return Err("invalid or oversized PNG image".into());
    }
    let raw_len = required.saturating_add(image.height as usize);
    let max_png_bytes = raw_len
        .saturating_add(raw_len.div_ceil(u16::MAX as usize).saturating_mul(5))
        .saturating_add(63);
    formatkit_image::encode_png_rgba(
        image,
        formatkit_image::PngEncodeOptions::STORED,
        max_png_bytes,
    )
    .map_err(|e| e.to_string())
}

fn decode_entry_bytes<'a>(
    bundle: &'a ParsedMapBundle,
    rom: &[u8],
    entry_id: &str,
) -> Result<(Option<&'a Asset>, Vec<u8>), String> {
    if let Ok(asset) = bundle.asset_map.asset(entry_id) {
        let stored = decode_asset(&bundle.asset_map, &bundle.charmaps, rom, entry_id)
            .map_err(|e| e.to_string())?;
        return Ok((Some(asset), stored.decoded));
    }
    if let LoadedAssetMap::FormatkitV1(doc) = &bundle.loaded {
        if let Some(entry) = doc.entries.iter().find(|e| e.id == entry_id) {
            let start = entry
                .offset
                .and_then(|o| usize::try_from(o).ok())
                .ok_or_else(|| format!("{entry_id}: entry has no valid offset"))?;
            let size = usize::try_from(entry.size)
                .map_err(|_| format!("{entry_id}: entry size overflows usize"))?;
            let end = start
                .checked_add(size)
                .filter(|&end| end <= rom.len())
                .ok_or_else(|| format!("{entry_id}: entry range exceeds ROM length"))?;
            return Ok((None, rom[start..end].to_vec()));
        }
    }
    Err(format!("unknown asset entry {entry_id:?}"))
}

fn resolve_option_palette(
    bundle: &ParsedMapBundle,
    rom: &[u8],
    asset_opt: Option<&Asset>,
    palette_id: Option<&str>,
    palette_index: Option<u8>,
    colors: usize,
) -> Result<[[u8; 4]; 16], String> {
    let pal_name = palette_id
        .filter(|s| !s.is_empty())
        .or_else(|| asset_opt.and_then(|a| a.relations.palette.as_deref()));
    if let Some(name) = pal_name {
        let set = palette_colors(&bundle.asset_map, &bundle.charmaps, rom, &[name])
            .map_err(|e| e.to_string())?;
        let idx = if let Some(i) = palette_index {
            usize::from(i)
        } else if let Some(asset) = asset_opt {
            asset
                .format
                .palette_index
                .unwrap_or_default()
                .usize()
                .unwrap_or(0)
        } else {
            0
        };
        Ok(set
            .get(idx)
            .copied()
            .flatten()
            .or_else(|| set.iter().copied().flatten().next())
            .unwrap_or_else(|| grayscale_rgba(colors)))
    } else {
        Ok(grayscale_rgba(colors))
    }
}

fn default_font_tile_order(asset: &Asset) -> Option<&'static str> {
    match (
        asset.format.tiles_wide.unwrap_or(1),
        asset.format.tiles_high.unwrap_or(1),
        asset.format.order.as_deref(),
    ) {
        (1, 2, _) => Some("1x2"),
        (2, 2, Some("column")) => Some("2x2-col"),
        (2, 2, _) => Some("2x2"),
        _ => None,
    }
}

#[derive(Debug, Default, Deserialize)]
struct PreviewOptions {
    #[serde(default)]
    pixel_format: Option<String>,
    #[serde(default)]
    tile_order: Option<String>,
    #[serde(default)]
    transparent_zero: Option<bool>,
    #[serde(default)]
    tiles_per_row: Option<u32>,
    #[serde(default)]
    palette_id: Option<String>,
    #[serde(default)]
    palette_index: Option<u8>,
}

/// Pure-Rust core implementation of [`preview_asset_with_options`].
pub fn preview_asset_with_options_impl(
    rom: &[u8],
    map_json: &str,
    asset_id: &str,
    options_json: &str,
) -> Result<Vec<u8>, String> {
    let opts: PreviewOptions = if options_json.trim().is_empty() {
        PreviewOptions::default()
    } else {
        serde_json::from_str(options_json).map_err(|e| format!("invalid options_json: {e}"))?
    };
    let bundle = load_map_and_charmaps(map_json)?;
    check_identity_cached(&bundle.asset_map, rom)?;

    let (asset_opt, decoded) = decode_entry_bytes(&bundle, rom, asset_id)?;
    let kind = asset_opt.map(|a| a.kind);
    let has_tile_layout_overrides =
        opts.pixel_format.is_some() || opts.tile_order.is_some() || opts.transparent_zero.is_some();

    let image = if kind == Some(Kind::Font) && !has_tile_layout_overrides {
        let asset = asset_opt.expect("Kind::Font implies asset_opt is Some");
        let pal_override = if opts.palette_id.is_some() || opts.palette_index.is_some() {
            let colors = TilePixelFormat::from_asset(asset)
                .map(TilePixelFormat::colors)
                .unwrap_or(16);
            let pal = resolve_option_palette(
                &bundle,
                rom,
                Some(asset),
                opts.palette_id.as_deref(),
                opts.palette_index,
                colors,
            )?;
            let mut bytes = [0u8; 64];
            for (i, c) in pal.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(c);
            }
            Some(bytes)
        } else {
            None
        };
        render_font_with_options(
            &bundle.asset_map,
            &bundle.charmaps,
            rom,
            asset,
            &decoded,
            pal_override.as_ref().map(<[u8; 64]>::as_slice),
            opts.tiles_per_row,
        )
        .map_err(|e| e.to_string())?
    } else if matches!(kind, Some(Kind::Tiles | Kind::Font))
        || (opts.pixel_format.is_some() && !matches!(kind, Some(Kind::Palette)))
    {
        let format = if let Some(ref raw) = opts.pixel_format {
            TilePixelFormat::parse(raw).map_err(|e| e.to_string())?
        } else if let Some(asset) = asset_opt {
            TilePixelFormat::from_asset(asset).map_err(|e| e.to_string())?
        } else {
            TilePixelFormat::Bpp2Planar
        };
        let fallback_order = asset_opt
            .filter(|a| a.kind == Kind::Font)
            .and_then(default_font_tile_order);
        let arrangement = parse_tile_order(opts.tile_order.as_deref().or(fallback_order))
            .map_err(|e| e.to_string())?;
        let tiles = format.decode_tiles(&decoded).map_err(|e| e.to_string())?;
        let palette = resolve_option_palette(
            &bundle,
            rom,
            asset_opt,
            opts.palette_id.as_deref(),
            opts.palette_index,
            format.colors(),
        )?;
        let default_cols = asset_opt
            .and_then(|a| a.format.width)
            .and_then(|w| w.usize().ok())
            .and_then(|w| u32::try_from(w).ok())
            .filter(|&w| w > 0)
            .unwrap_or(16);
        let tiles_per_row = opts.tiles_per_row.unwrap_or(default_cols);
        render_tiles_arranged(
            &tiles,
            &palette,
            TileArrangeOptions {
                arrangement,
                tiles_per_row,
                transparent_zero: opts.transparent_zero.unwrap_or(false),
                max_tiles_dim: MAX_TILES_DIM,
                max_image_bytes: MAX_WASM_IMAGE_BYTES,
            },
        )
        .map_err(|e| e.to_string())?
    } else if let Some(asset) = asset_opt {
        match asset.kind {
            Kind::Palette => {
                let set = palette_colors(&bundle.asset_map, &bundle.charmaps, rom, &[asset_id])
                    .map_err(|e| e.to_string())?;
                render_palette_swatch_for(asset, &set).map_err(|e| e.to_string())?
            }
            Kind::Tilemap if !asset.relations.tiles.is_empty() => {
                if opts.palette_id.is_some()
                    || opts.palette_index.is_some()
                    || opts.transparent_zero.is_some()
                {
                    render_tilemap_with_options(
                        &bundle.asset_map,
                        &bundle.charmaps,
                        rom,
                        asset_id,
                        TilemapRenderOptions {
                            palette_id: opts.palette_id.as_deref(),
                            palette_index: opts.palette_index,
                            transparent_zero: opts.transparent_zero.unwrap_or(false),
                        },
                    )
                    .map_err(|e| e.to_string())?
                } else {
                    render_tilemap(&bundle.asset_map, &bundle.charmaps, rom, asset_id)
                        .map_err(|e| e.to_string())?
                }
            }
            Kind::SpriteTable if !asset.relations.tiles.is_empty() => {
                render_sprites(&bundle.asset_map, &bundle.charmaps, rom, asset_id)
                    .map_err(|e| e.to_string())?
            }
            _ => {
                return Err(format!(
                    "{asset_id}: asset kind {:?} cannot be rendered as PNG without explicit pixel_format",
                    asset.kind
                ));
            }
        }
    } else {
        return Err(format!(
            "{asset_id}: raw entry requires explicit pixel_format to render as PNG"
        ));
    };

    encode_rgba_png(&image)
}

/// Decode and preview a mapped asset as RGBA PNG bytes with optional overrides
/// (`pixel_format`, `tile_order`, `transparent_zero`, `tiles_per_row`,
/// `palette_id`, `palette_index`).
#[wasm_bindgen]
pub fn preview_asset_with_options(
    rom: &[u8],
    map_json: &str,
    asset_id: &str,
    options_json: &str,
) -> Result<Vec<u8>, JsValue> {
    preview_asset_with_options_impl(rom, map_json, asset_id, options_json)
        .map_err(|e| JsValue::from_str(&e))
}

#[derive(Debug, Default, Deserialize)]
struct TilemapCompositeOptions {
    #[serde(default)]
    width_tiles: Option<u32>,
    #[serde(default)]
    height_tiles: Option<u32>,
    #[serde(default)]
    pixel_format: Option<String>,
    #[serde(default)]
    color: Option<bool>,
    #[serde(default)]
    transparent_zero: Option<bool>,
    #[serde(default)]
    tile_base: Option<u32>,
    #[serde(default)]
    palette_offset: Option<u8>,
}

/// Pure-Rust core implementation of [`render_tilemap_composite`].
pub fn render_tilemap_composite_impl(
    rom: &[u8],
    map_json: &str,
    tilemap_id: &str,
    tileset_id: &str,
    palette_id: Option<&str>,
    options_json: Option<&str>,
) -> Result<Vec<u8>, String> {
    let opts: TilemapCompositeOptions = match options_json.map(str::trim) {
        None | Some("") => TilemapCompositeOptions::default(),
        Some(raw) => serde_json::from_str(raw).map_err(|e| format!("invalid options_json: {e}"))?,
    };
    let bundle = load_map_and_charmaps(map_json)?;
    check_identity_cached(&bundle.asset_map, rom)?;

    let (tm_asset, tm_bytes) = decode_entry_bytes(&bundle, rom, tilemap_id)?;
    let (ts_asset, ts_bytes) = decode_entry_bytes(&bundle, rom, tileset_id)?;

    let max_composite_bytes = (MAX_TILES_DIM as usize * 8) * (MAX_TILES_DIM as usize * 8) * 4;
    let image = render_tilemap_composite_image(
        &bundle.asset_map,
        &bundle.charmaps,
        rom,
        TilemapCompositeParams {
            tm_asset,
            tm_bytes: &tm_bytes,
            ts_asset,
            ts_bytes: &ts_bytes,
            palette_id,
            width_tiles: opts.width_tiles,
            height_tiles: opts.height_tiles,
            pixel_format: opts.pixel_format.as_deref(),
            color: opts.color,
            transparent_zero: opts.transparent_zero.unwrap_or(false),
            tile_base: opts.tile_base.unwrap_or(0),
            palette_offset: opts.palette_offset.unwrap_or(0),
            max_tiles_dim: MAX_TILES_DIM,
            max_image_bytes: max_composite_bytes,
        },
    )
    .map_err(|e| e.to_string())?;
    encode_rgba_png(&image)
}

/// Composite a WonderSwan tilemap (raw or compressed) with a tileset (raw or
/// compressed) and optional palette, returning RGBA PNG bytes.
#[wasm_bindgen]
pub fn render_tilemap_composite(
    rom: &[u8],
    map_json: &str,
    tilemap_id: &str,
    tileset_id: &str,
    palette_id: Option<String>,
    options_json: Option<String>,
) -> Result<Vec<u8>, JsValue> {
    render_tilemap_composite_impl(
        rom,
        map_json,
        tilemap_id,
        tileset_id,
        palette_id.as_deref(),
        options_json.as_deref(),
    )
    .map_err(|e| JsValue::from_str(&e))
}

/// Internal PPU layer split output converted to a JS object at the WASM boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PpuSplitOutput {
    pub width: u32,
    pub height: u32,
    pub mode: &'static str,
    pub bg1_enabled: bool,
    pub bg2_enabled: bool,
    pub oam_enabled: bool,
    pub sprite_count: usize,
    pub composite: Vec<u8>,
    pub bg1: Vec<u8>,
    pub bg2: Vec<u8>,
    pub oam: Vec<u8>,
}

/// Pure-Rust core implementation of [`split_ppu_layers`].
///
/// Renders separated hardware PPU layers (`composite`, `bg1`, `bg2`, `oam`) as
/// 224x144 RGBA PNG byte buffers plus display mode and layer metadata.
pub fn split_ppu_layers_impl(ram: &[u8], ports: &[u8]) -> Result<PpuSplitOutput, String> {
    let layers = ws_gfx::render_ppu_layers(ram, ports).map_err(|e| e.to_string())?;
    let encode = |rgba: Vec<u8>| -> Result<Vec<u8>, String> {
        let img = Image::try_new(layers.width, layers.height, rgba).map_err(|e| e.to_string())?;
        encode_rgba_png(&img)
    };
    Ok(PpuSplitOutput {
        width: layers.width,
        height: layers.height,
        mode: layers.mode.as_str(),
        bg1_enabled: layers.bg1_enabled,
        bg2_enabled: layers.bg2_enabled,
        oam_enabled: layers.oam_enabled,
        sprite_count: layers.sprite_count,
        composite: encode(layers.composite)?,
        bg1: encode(layers.bg1)?,
        bg2: encode(layers.bg2)?,
        oam: encode(layers.oam)?,
    })
}

/// Split a WonderSwan Work RAM dump (>= 16 KiB Mono or 64 KiB WSC) and a 256-byte
/// I/O port dump into `{ width, height, mode, bg1_enabled, bg2_enabled, oam_enabled,
/// sprite_count, composite, bg1, bg2, oam }` where each layer is a PNG `Uint8Array`.
#[wasm_bindgen]
pub fn split_ppu_layers(ram: &[u8], ports: &[u8]) -> Result<JsValue, JsValue> {
    let out = split_ppu_layers_impl(ram, ports).map_err(|e| JsValue::from_str(&e))?;
    let obj = Object::new();
    set_prop(&obj, "width", &JsValue::from_f64(f64::from(out.width)))?;
    set_prop(&obj, "height", &JsValue::from_f64(f64::from(out.height)))?;
    set_prop(&obj, "mode", &JsValue::from_str(out.mode))?;
    set_prop(&obj, "bg1_enabled", &JsValue::from_bool(out.bg1_enabled))?;
    set_prop(&obj, "bg2_enabled", &JsValue::from_bool(out.bg2_enabled))?;
    set_prop(&obj, "oam_enabled", &JsValue::from_bool(out.oam_enabled))?;
    set_prop(
        &obj,
        "sprite_count",
        &JsValue::from_f64(out.sprite_count as f64),
    )?;
    set_prop(
        &obj,
        "composite",
        &Uint8Array::from(out.composite.as_slice()),
    )?;
    set_prop(&obj, "bg1", &Uint8Array::from(out.bg1.as_slice()))?;
    set_prop(&obj, "bg2", &Uint8Array::from(out.bg2.as_slice()))?;
    set_prop(&obj, "oam", &Uint8Array::from(out.oam.as_slice()))?;
    Ok(obj.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ws_assets::fix_checksum;

    fn synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; ws_rom::MIN_ROM_SIZE];
        let footer = rom.len() - ws_rom::FOOTER_SIZE;
        rom[footer] = 0xea; // far jump opcode
        rom[footer + 1..footer + 3].copy_from_slice(&0x0000u16.to_le_bytes());
        rom[footer + 3..footer + 5].copy_from_slice(&0xf000u16.to_le_bytes());
        rom[footer + 5] = 0x00; // maintenance
        rom[footer + 6] = 0x01; // publisher: Bandai
        rom[footer + 7] = 0x01; // color
        rom[footer + 8] = 0x42; // game_id
        rom[footer + 9] = 0x00; // version
        rom[footer + 10] = 0x00; // rom size code
        rom[footer + 11] = 0x01; // save code: SRAM 32 KiB
        rom[footer + 12] = 0x04; // horizontal, 16-bit bus
        rom[footer + 13] = 0x01; // Bandai2003 mapper

        // Synthetic 2bpp planar tile at 0x0100 (16 bytes)
        for i in 0..16 {
            rom[0x0100 + i] = (i as u8).wrapping_mul(17);
        }
        // Synthetic RGB444 palette at 0x0200 (32 bytes = 16 colors)
        for c in 0..16usize {
            let word = ((c as u16) << 8) | ((15 - c as u16) << 4) | (c as u16);
            rom[0x0200 + c * 2..0x0200 + c * 2 + 2].copy_from_slice(&word.to_le_bytes());
        }
        // Synthetic unsigned 8-bit PCM at 0x0300 (64 bytes)
        for i in 0..64 {
            rom[0x0300 + i] = ((i * 4) & 0xff) as u8;
        }
        // Synthetic ASCII text at 0x0400 ("HI" + 0x00 terminator)
        rom[0x0400..0x0403].copy_from_slice(b"HI\0");
        // Synthetic raw data table at 0x0500 (8 bytes)
        rom[0x0500..0x0508].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

        fix_checksum(&mut rom).expect("fix checksum");
        rom
    }

    fn synthetic_asset_map(rom: &[u8]) -> String {
        let sha = sha256_hex(rom);
        json!({
            "schema": "swankit-asset-map/1",
            "rom": {
                "sha256": sha,
                "size": rom.len()
            },
            "charmaps": {
                "ascii": {
                    "inline": {
                        "schema": "swankit-charmap/1",
                        "entries": [
                            { "bytes": "48", "text": "H" },
                            { "bytes": "49", "text": "I" }
                        ],
                        "controls": [
                            { "code": 0, "ends": true }
                        ]
                    }
                }
            },
            "assets": [
                {
                    "id": "tiles.sample",
                    "kind": "tiles",
                    "offset": "0x0100",
                    "length": 16,
                    "format": { "bpp": 2, "layout": "planar" },
                    "relations": { "palette": "pal.sample" }
                },
                {
                    "id": "pal.sample",
                    "kind": "palette",
                    "offset": "0x0200",
                    "length": 32,
                    "format": { "palette_format": "rgb444" }
                },
                {
                    "id": "pcm.sample",
                    "kind": "pcm",
                    "offset": "0x0300",
                    "length": 64,
                    "format": { "sample_rate": 8000, "sample_format": "u8" }
                },
                {
                    "id": "text.sample",
                    "kind": "text",
                    "offset": "0x0400",
                    "length": 3,
                    "relations": { "charmap": "ascii" }
                },
                {
                    "id": "table.sample",
                    "kind": "data-table",
                    "offset": "0x0500",
                    "length": 8
                }
            ]
        })
        .to_string()
    }

    #[test]
    fn identify_rom_parses_header_and_sha256() {
        let rom = synthetic_rom();
        let out: Value = serde_json::from_str(&identify_rom_impl(&rom).expect("identify")).unwrap();
        assert_eq!(out["sha256"], sha256_hex(&rom));
        assert_eq!(out["size"], ws_rom::MIN_ROM_SIZE);
        assert_eq!(out["publisher"], "Bandai");
        assert_eq!(out["mapper"], "Bandai2003");
        assert_eq!(out["color"], true);
        assert_eq!(out["system"], "color");
        assert_eq!(out["orientation"], "horizontal");
        assert_eq!(out["save_bytes"], 32_768);
        assert_eq!(out["checksum_ok"], true);
    }

    #[test]
    fn verify_asset_map_reports_ok_and_per_entry_status() {
        let rom = synthetic_rom();
        let map = synthetic_asset_map(&rom);
        let out: Value =
            serde_json::from_str(&verify_asset_map_impl(&rom, &map).expect("verify")).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["assets"], 5);
        assert_eq!(out["error_count"], 0);
        let entries = out["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 5);
        assert!(entries.iter().all(|e| e["ok"] == true));
    }

    #[test]
    fn preview_asset_decodes_image_wav_text_and_bytes() {
        let rom = synthetic_rom();
        let map = synthetic_asset_map(&rom);

        // Tiles with custom tiles_per_row and RGB444 palette override
        let mut custom_pal = vec![0u8; 32];
        custom_pal[0..2].copy_from_slice(&0x0f00u16.to_le_bytes()); // red
        let tiles =
            preview_asset_impl(&rom, &map, "tiles.sample", Some(&custom_pal), Some(1), None)
                .expect("tiles preview");
        match tiles {
            PreviewOutput::Image {
                width,
                height,
                rgba,
            } => {
                assert_eq!((width, height), (8, 8));
                assert_eq!(rgba.len(), 8 * 8 * 4);
            }
            other => panic!("expected image, got {other:?}"),
        }

        // Palette swatch
        let pal = preview_asset_impl(&rom, &map, "pal.sample", None, None, None).expect("pal");
        match pal {
            PreviewOutput::Image {
                width,
                height,
                rgba,
            } => {
                assert_eq!((width, height), (128, 8));
                assert_eq!(rgba.len(), 128 * 8 * 4);
            }
            other => panic!("expected palette image, got {other:?}"),
        }

        // PCM -> WAV with sample_rate override
        let wav =
            preview_asset_impl(&rom, &map, "pcm.sample", None, None, Some(16_000)).expect("wav");
        match wav {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 16_000);
                assert_eq!(&wav[0..4], b"RIFF");
                assert_eq!(&wav[8..12], b"WAVE");
            }
            other => panic!("expected wav, got {other:?}"),
        }

        // Text
        let text = preview_asset_impl(&rom, &map, "text.sample", None, None, None).expect("text");
        assert_eq!(
            text,
            PreviewOutput::Text {
                text: "HI".to_owned()
            }
        );

        // Raw table bytes
        let raw = preview_asset_impl(&rom, &map, "table.sample", None, None, None).expect("bytes");
        match raw {
            PreviewOutput::Bytes { data, format_id } => {
                assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
                assert_eq!(format_id, "ws.data.table");
            }
            other => panic!("expected bytes, got {other:?}"),
        }
    }

    #[test]
    fn replace_asset_and_ips_round_trip() {
        let rom = synthetic_rom();
        let map = synthetic_asset_map(&rom);
        let replacement = [9u8, 8, 7, 6, 5, 4, 3, 2];

        let diff = replace_asset_and_diff_impl(&rom, &map, "table.sample", &replacement)
            .expect("replace and diff");
        assert_eq!(&diff.patched_rom[0x0500..0x0508], &replacement);

        // Footer checksum must remain valid after replacement
        let id_after: Value =
            serde_json::from_str(&identify_rom_impl(&diff.patched_rom).expect("id")).unwrap();
        assert_eq!(id_after["checksum_ok"], true);

        // Applying the generated IPS patch reproduces patched_rom byte-for-byte
        let applied = apply_ips_impl(&rom, &diff.ips_patch).expect("apply ips");
        assert_eq!(applied, diff.patched_rom);
    }

    #[test]
    fn formatkit_v1_and_rle_pcm_00_preview_work() {
        let mut rom = synthetic_rom();
        let pcm_samples = vec![0x80u8; 32];
        let encoded_rle = ws_compress::rle_pcm_00::encode(&pcm_samples).expect("encode rle-pcm-00");
        rom[0x0600..0x0600 + encoded_rle.len()].copy_from_slice(&encoded_rle);
        // Signed 8-bit PCM at 0x0700
        rom[0x0700..0x0720].copy_from_slice(&[0x7fu8; 32]);
        fix_checksum(&mut rom).expect("fix checksum");

        let sha = sha256_hex(&rom);
        let fk_map = json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "pcm.rle",
                    "offset": 0x0600,
                    "size": encoded_rle.len(),
                    "status": "mapped",
                    "format_id": "ws.codec.rle-pcm-00",
                    "mapping": { "kind": "compressed" }
                },
                {
                    "id": "pcm.packed",
                    "offset": 0x0680,
                    "size": 8,
                    "status": "mapped",
                    "format_id": "ws.audio.sfx",
                    "mapping": {
                        "kind": "raw-audio",
                        "inner_format": "ws.sound.wave-stream-pcm",
                        "params": { "encoding": "pcm-u4-packed" }
                    }
                },
                {
                    "id": "pcm.signed",
                    "offset": 0x0700,
                    "size": 32,
                    "status": "mapped",
                    "format_id": "ws.pcm.s8",
                    "mapping": {
                        "kind": "raw-audio",
                        "params": { "format": { "sample_rate": 12000 } }
                    }
                }
            ]
        })
        .to_string();

        let verified: Value =
            serde_json::from_str(&verify_asset_map_impl(&rom, &fk_map).expect("verify fk"))
                .unwrap();
        assert_eq!(verified["ok"], true);
        assert_eq!(verified["schema"], "formatkit.asset-map.v1");

        for rate in [None, Some(8000)] {
            match preview_asset_impl(&rom, &fk_map, "pcm.packed", None, None, rate).unwrap() {
                PreviewOutput::Wav { sample_rate, wav } => {
                    assert_eq!(sample_rate, rate.unwrap_or(12_000));
                    assert_eq!(wav.len(), 44 + 16 * 2);
                }
                other => panic!("expected packed wave preview, got {other:?}"),
            }
        }

        let rle_wav =
            preview_asset_impl(&rom, &fk_map, "pcm.rle", None, None, Some(11_025)).expect("rle");
        match rle_wav {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 11_025);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for rle-pcm-00, got {other:?}"),
        }

        let s8_wav = preview_asset_impl(&rom, &fk_map, "pcm.signed", None, None, None).expect("s8");
        match s8_wav {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 12_000);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for pcm.s8, got {other:?}"),
        }

        // Verify dpcm-4bit-nibble also previews as WAV in swankit-wasm
        let mut rom2 = vec![0u8; 256];
        let dpcm4_enc = ws_compress::dpcm_4bit_nibble::encode(&pcm_samples).expect("encode dpcm4");
        rom2[0..dpcm4_enc.len()].copy_from_slice(&dpcm4_enc);
        let fk_dpcm4 = json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom2) },
                "total_bytes": rom2.len()
            },
            "entries": [{
                "id": "voice.dpcm4",
                "offset": 0,
                "size": dpcm4_enc.len(),
                "status": "mapped",
                "format_id": "ws.codec.dpcm-4bit-nibble",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "sample_rate": 12000 } }
                }
            }]
        })
        .to_string();
        match preview_asset_impl(&rom2, &fk_dpcm4, "voice.dpcm4", None, None, None).expect("dpcm4")
        {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 12_000);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for dpcm-4bit-nibble, got {other:?}"),
        }

        // Verify dpcm-4bit-sm and wave-4bit-packed preview as WAV with header-inferred sample rates
        let mut rom3 = vec![0u8; 256];
        let dpcm_sm_enc =
            ws_compress::dpcm_4bit_sm::encode_with_params(&[128, 130, 134, 132, 126], 2, 2)
                .expect("encode dpcm-4bit-sm");
        let wave4_enc =
            ws_compress::wave_4bit_packed::encode_with_rate(&[0x40, 0x80, 0xc0, 0x80], 1)
                .expect("encode wave-4bit-packed");
        rom3[0..dpcm_sm_enc.len()].copy_from_slice(&dpcm_sm_enc);
        rom3[64..64 + wave4_enc.len()].copy_from_slice(&wave4_enc);
        let fk_r10_audio = json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom3) },
                "total_bytes": rom3.len()
            },
            "entries": [
                {
                    "id": "voice.dpcm_sm",
                    "offset": 0,
                    "size": dpcm_sm_enc.len(),
                    "status": "mapped",
                    "format_id": "ws.codec.dpcm-4bit-sm",
                    "mapping": { "kind": "compressed" }
                },
                {
                    "id": "voice.wave4",
                    "offset": 64,
                    "size": wave4_enc.len(),
                    "status": "mapped",
                    "format_id": "ws.codec.wave-4bit-packed",
                    "mapping": { "kind": "compressed" }
                }
            ]
        })
        .to_string();
        match preview_asset_impl(&rom3, &fk_r10_audio, "voice.dpcm_sm", None, None, None)
            .expect("dpcm-4bit-sm")
        {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 6_000);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for dpcm-4bit-sm, got {other:?}"),
        }
        match preview_asset_impl(&rom3, &fk_r10_audio, "voice.wave4", None, None, None)
            .expect("wave-4bit-packed")
        {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 12_000);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for wave-4bit-packed, got {other:?}"),
        }

        // Round 2 DPCM 6-bit WAV preview
        let dpcm6_pcm: Vec<u8> = (0..32)
            .map(|i| (128i32 + ((i % 12) - 6) * 2) as u8)
            .collect();
        let dpcm6_enc = ws_compress::dpcm_6bit::encode(&dpcm6_pcm).unwrap();
        let mut rom4 = vec![0u8; 64];
        rom4[0..dpcm6_enc.len()].copy_from_slice(&dpcm6_enc);
        let fk_dpcm6 = json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "total_bytes": rom4.len(),
                "fingerprint": { "rom_sha256": ws_assets::sha256_hex(&rom4) }
            },
            "entries": [{
                "id": "voice.dpcm6",
                "offset": 0,
                "size": dpcm6_enc.len(),
                "status": "mapped",
                "format_id": "ws.codec.dpcm-6bit",
                "mapping": {
                    "kind": "compressed",
                    "params": { "format": { "sample_rate": 6000 } }
                }
            }]
        })
        .to_string();
        match preview_asset_impl(&rom4, &fk_dpcm6, "voice.dpcm6", None, None, None)
            .expect("dpcm-6bit")
        {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 6_000);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for dpcm-6bit, got {other:?}"),
        }
    }

    #[test]
    fn ambiguous_save_requires_explicit_title() {
        let error = inspect_save_impl(&[0xaa; 32768], None).unwrap_err();
        assert!(error.contains("specify title_id explicitly"), "{error}");
    }

    #[test]
    fn list_save_defs_contains_all_bundled_definitions() {
        let defs: Value =
            serde_json::from_str(&list_save_defs_impl().expect("list_save_defs")).expect("json");
        let arr = defs.as_array().expect("array");
        assert_eq!(arr.len(), ws_saves::format_summaries().len());
        assert!(arr.len() >= 193);
        assert!(arr.iter().all(|d| {
            d["id"].is_string()
                && d["title"].is_string()
                && d["media"].is_string()
                && d["size"].is_u64()
                && d["field_count"].is_u64()
        }));
    }

    #[test]
    fn inspect_and_edit_save_repairs_checksums_and_copy_groups() {
        let formats = ws_saves::formats().expect("formats");
        let ctx = DecodeContext::default();
        // Pick a bundled definition with a copy group whose repaired buffer is recognized as usable.
        let (target_fmt, base_save, group_field_idx, new_val) = formats
            .iter()
            .filter(|f| !f.copy_groups().is_empty())
            .find_map(|f| {
                let sz = f.definition()["media"][0]["sizes"][0].as_u64()? as usize;
                let buf = [0x00u8, 0x01u8].into_iter().find_map(|fill| {
                    let mut b = vec![fill; sz];
                    f.fix_with_context(&mut b, "save.bin", &ctx).ok()?;
                    f.recognize_with_context(&b, "save.bin", &ctx)
                        .ok()?
                        .as_ref()?;
                    Some(b)
                })?;
                let (field_idx, val) = f.copy_groups().iter().find_map(|group| {
                    let field_idx = *group.fields.first()?;
                    let field = &f.fields[field_idx];
                    let val = match (field.size, field.encoding.as_str()) {
                        (1, "u8") => json!(7),
                        (2, "u16le") => json!(42),
                        (4, "u32le") => json!(1234),
                        _ => return None,
                    };
                    if f.validate_field_value(field_idx, &val).is_err() {
                        return None;
                    }
                    let mut probe = buf.clone();
                    for &m in &group.fields {
                        f.set_field(&mut probe, m, &val).ok()?;
                    }
                    f.fix_with_context(&mut probe, "save.bin", &ctx).ok()?;
                    f.recognize_with_context(&probe, "save.bin", &ctx)
                        .ok()?
                        .as_ref()?;
                    if f.fields[field_idx].read(&probe).ok()? != val {
                        return None;
                    }
                    Some((field_idx, val))
                })?;
                Some((f, buf, field_idx, val))
            })
            .expect("bundled copy_groups definition with usable repaired save");

        // Inspect with explicit title_id
        let inspected: Value = serde_json::from_str(
            &inspect_save_impl(&base_save, Some(&target_fmt.id)).expect("inspect"),
        )
        .unwrap();
        assert_eq!(inspected["id"], target_fmt.id);
        assert_eq!(
            inspected["fields"].as_array().unwrap().len(),
            target_fmt.fields.len()
        );

        // Edit via field index; all copy_group members should be synchronized
        let edits = json!([{ "field": group_field_idx, "value": new_val }]).to_string();
        let patched = edit_save_impl(&base_save, &target_fmt.id, &edits).expect("edit save");
        let group = target_fmt.copy_group_for_field(group_field_idx).unwrap();
        for &member_idx in &group.fields {
            let read_back = target_fmt.fields[member_idx]
                .read(&patched)
                .expect("read member");
            assert_eq!(read_back, new_val);
        }
    }

    fn png_dims(png: &[u8]) -> (u32, u32) {
        assert!(png.len() >= 24, "PNG too short");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        (w, h)
    }

    fn synthetic_sdk_sound_rom() -> Vec<u8> {
        // Minimal 64 KiB ROM containing a valid standard SDK driver + 1 playable BGM track.
        let mut rom = vec![0x90u8; 0x10000];
        let put = |buf: &mut [u8], pos: &mut usize, bytes: &[u8]| {
            buf[*pos..*pos + bytes.len()].copy_from_slice(bytes);
            *pos += bytes.len();
        };
        let put16 = |buf: &mut [u8], pos: &mut usize, val: u16| {
            buf[*pos..*pos + 2].copy_from_slice(&val.to_le_bytes());
            *pos += 2;
        };

        let slots = 0x0400u16;
        let stride = 42u16;
        let pitch_table = 0x0800u16;
        let wave_bank = 0x0900u16;
        let vibrato_table = 0x0a00u16;
        let track_table = 0x0b00u16;
        let sweep_table = 0x0c00u16;
        let env_groups = 0x0c50u16;
        let env_volumes = 0x0830u16;

        let mut p = 0x0100usize;
        // Play loop
        put(&mut rom, &mut p, &[0x51, 0xa3]);
        put16(&mut rom, &mut p, 0x0560); // play_index
        put(&mut rom, &mut p, &[0xbf]);
        put16(&mut rom, &mut p, track_table);
        put(
            &mut rom,
            &mut p,
            &[0xd1, 0xe0, 0x8b, 0xc8, 0xd1, 0xe0, 0x03, 0xc1, 0x03, 0xf8],
        );

        // Tick output-route head + scan
        p = 0x0200;
        put(&mut rom, &mut p, &[0xe4, 0x91, 0x3a, 0x06]);
        put16(&mut rom, &mut p, 0x055c); // route_last
        put(&mut rom, &mut p, &[0x74, 0x10, 0xa2]);
        put16(&mut rom, &mut p, 0x055c);
        put(&mut rom, &mut p, &[0xa8, 0x80, 0x90, 0x90]);

        put(&mut rom, &mut p, &[0xa0]);
        put16(&mut rom, &mut p, 0x055b); // first_track
        put(&mut rom, &mut p, &[0xa2]);
        put16(&mut rom, &mut p, 0x0555); // track_index
        put(&mut rom, &mut p, &[0xc6, 0x06]);
        put16(&mut rom, &mut p, 0x0550); // taken_mask
        put(&mut rom, &mut p, &[0x00, 0xfe, 0x06]);
        put16(&mut rom, &mut p, 0x0554); // phase_counter
        put(&mut rom, &mut p, &[0xbe]);
        put16(&mut rom, &mut p, slots);

        // Channel index + bits
        put(
            &mut rom,
            &mut p,
            &[0x8a, 0x4c, 0x02, 0x80, 0xe1, 0x03, 0x88, 0x0e],
        );
        put16(&mut rom, &mut p, 0x0552);
        put(
            &mut rom,
            &mut p,
            &[
                0xfe, 0xc1, 0xb0, 0x88, 0xd0, 0xc0, 0xfe, 0xc9, 0x75, 0xfa, 0xa2,
            ],
        );
        put16(&mut rom, &mut p, 0x0553);

        // Vibrato
        put(&mut rom, &mut p, &[0xbb]);
        put16(&mut rom, &mut p, vibrato_table);
        put(
            &mut rom,
            &mut p,
            &[
                0x03, 0xd8, 0x8b, 0x54, 0x10, 0x2e, 0x8a, 0x07, 0x98, 0x03, 0xc2, 0xba, 0x80, 0x00,
            ],
        );

        // Envelope
        put(&mut rom, &mut p, &[0xbf]);
        put16(&mut rom, &mut p, env_groups);
        put(
            &mut rom,
            &mut p,
            &[
                0x83, 0xef, 0x10, 0x03, 0xf8, 0x8a, 0x64, 0x08, 0x2e, 0x8a, 0x05, 0x24, 0xf0, 0x0a,
                0xc4, 0xbf,
            ],
        );
        put16(&mut rom, &mut p, env_volumes);
        put(
            &mut rom,
            &mut p,
            &[0x32, 0xe4, 0x03, 0xf8, 0x2e, 0x8a, 0x05, 0x88, 0x44, 0x26],
        );

        // Slot stride
        put(&mut rom, &mut p, &[0x83, 0xc6, stride as u8, 0xfe, 0x06]);
        put16(&mut rom, &mut p, 0x0555);
        put(&mut rom, &mut p, &[0x80, 0x3e]);
        put16(&mut rom, &mut p, 0x0555);
        put(&mut rom, &mut p, &[0x08]);

        // Control merge
        put(&mut rom, &mut p, &[0xe4, 0x90, 0x8a, 0x26]);
        put16(&mut rom, &mut p, 0x0551);
        put(
            &mut rom,
            &mut p,
            &[0x80, 0xe4, 0x0f, 0x0a, 0xc4, 0x80, 0x3e],
        );
        put16(&mut rom, &mut p, 0x055e);
        put(
            &mut rom,
            &mut p,
            &[0x00, 0x74, 0x02, 0x0c, 0x22, 0xe6, 0x90, 0xa0],
        );
        put16(&mut rom, &mut p, 0x055a);
        put(&mut rom, &mut p, &[0x22, 0x06]);
        put16(&mut rom, &mut p, 0x0558);
        put(&mut rom, &mut p, &[0x74, 0x10, 0xbb]);
        put16(&mut rom, &mut p, 0x0406);
        put(&mut rom, &mut p, &[0x8a, 0x26]);
        put16(&mut rom, &mut p, 0x0559);

        // Fetch prefix at 0x0480
        p = 0x0480;
        put(&mut rom, &mut p, &[0x32, 0xe4, 0xbb]);
        put16(&mut rom, &mut p, pitch_table);
        put(&mut rom, &mut p, &[0x03, 0xd8, 0x2e, 0x8b, 0x1f]);

        // Wave copy
        put(&mut rom, &mut p, &[0xbf]);
        put16(&mut rom, &mut p, 0x0564);
        put(&mut rom, &mut p, &[0x8a, 0x0e]);
        put16(&mut rom, &mut p, 0x0552);
        put(
            &mut rom,
            &mut p,
            &[
                0x32, 0xed, 0x03, 0xf9, 0x8a, 0x44, 0x25, 0x3a, 0x05, 0x74, 0x10, 0x88, 0x05, 0x32,
                0xe4, 0x56, 0xbe,
            ],
        );
        put16(&mut rom, &mut p, wave_bank);
        put(&mut rom, &mut p, &[0x32, 0xe4, 0x03, 0xf0, 0xbf]);
        put16(&mut rom, &mut p, 0x0600); // wave_ram

        // Sweep table
        put(
            &mut rom,
            &mut p,
            &[0xe6, 0x8d, 0x8a, 0xc4, 0x25, 0x0f, 0x00, 0x48, 0xbe],
        );
        put16(&mut rom, &mut p, sweep_table);
        put(
            &mut rom,
            &mut p,
            &[0x03, 0xf0, 0x2e, 0x8a, 0x04, 0xe6, 0x8c],
        );

        // Voice clear/start helper calls
        let cv_off = 0x0680u16;
        put(&mut rom, &mut p, &[0x9a]);
        put16(&mut rom, &mut p, cv_off);
        put16(&mut rom, &mut p, 0xf000);
        put(
            &mut rom,
            &mut p,
            &[0x8a, 0xc8, 0x32, 0xed, 0x8a, 0x44, 0x0c, 0x32, 0xe4],
        );
        put(&mut rom, &mut p, &[0x9a]);
        put16(&mut rom, &mut p, 0x06a0);
        put16(&mut rom, &mut p, 0xf000);

        // Fetch prologue at 0x0580
        p = 0x0580;
        put(
            &mut rom,
            &mut p,
            &[
                0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0xff, 0x04,
                0x26, 0x8a, 0x07, 0x43,
            ],
        );
        rom[0x0580 + 26] = 0xe9;

        // clear_voice at 0x0680
        p = usize::from(cv_off);
        put(&mut rom, &mut p, &[0xc6, 0x06]);
        put16(&mut rom, &mut p, 0x055e);
        put(&mut rom, &mut p, &[0x00, 0xc7, 0x06]);
        put16(&mut rom, &mut p, 0x0570); // voice_state
        put(&mut rom, &mut p, &[0x00, 0x00]);

        // Pitch table + wave 0
        for class in 0..12u16 {
            let period = 1000u16 - class * 30;
            let at = usize::from(pitch_table) + usize::from(class) * 2;
            rom[at..at + 2].copy_from_slice(&period.to_le_bytes());
        }
        rom[usize::from(wave_bank)..usize::from(wave_bank) + 8].fill(0x00);
        rom[usize::from(wave_bank) + 8..usize::from(wave_bank) + 16].fill(0xff);

        // Track table: 1 track (slot 0, ch 0, seq at 0x2000), sentinel 0xffff
        let tt = usize::from(track_table);
        rom[tt..tt + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x20]);
        rom[tt + 6..tt + 12].fill(0xff);
        rom[0x2000..0x2008].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x40, 0x06, 0xff, 0x00]);
        rom
    }

    #[test]
    fn discover_and_render_sound_tracks_round_trip_and_errors() {
        let rom = synthetic_sdk_sound_rom();
        let disc_json = discover_sound_tracks_impl(&rom).expect("discover sound tracks");
        let disc: Value = serde_json::from_str(&disc_json).unwrap();
        assert_eq!(disc["driver"], "ws.sound.sdk");
        let tracks = disc["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0]["index"], 0);
        assert_eq!(tracks[0]["offset"], 0x2000);
        assert_eq!(tracks[0]["kind"], "bgm");

        let wav = render_sound_track_wav_impl(&rom, 0, 2.0).expect("render wav");
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");

        // Error handling on OOB track, empty ROM, garbage ROM
        assert!(render_sound_track_wav_impl(&rom, 5, 2.0).is_err());
        assert!(discover_sound_tracks_impl(&[]).is_err());
        assert!(discover_sound_tracks_impl(&[0xab; 1024]).is_err());
        assert!(render_sound_track_wav_impl(&[0xab; 1024], 0, 5.0).is_err());
    }

    #[test]
    fn preview_asset_with_options_formats_tile_orders_and_transparent_zero() {
        let mut rom = synthetic_rom();
        // Put 4 distinct 4bpp-packed tiles (128 bytes) at 0x0800
        // Tile 0: pixel (0,0) = 0 (transparent if enabled), pixel (1,0) = 1
        // Tile 1: all index 2; Tile 2: all index 3; Tile 3: all index 4
        rom[0x0800..0x0880].fill(0);
        rom[0x0800] = 0x01; // pixel 0 = 0, pixel 1 = 1
        rom[0x0820..0x0840].fill(0x22);
        rom[0x0840..0x0860].fill(0x33);
        rom[0x0860..0x0880].fill(0x44);

        // Two RGB444 palettes (64 bytes) at 0x0900
        for p in 0..2usize {
            for c in 0..16usize {
                let word = if p == 0 {
                    ((c as u16) << 8) | 0x000f
                } else {
                    ((c as u16) << 4) | 0x0f00
                };
                let at = 0x0900 + (p * 16 + c) * 2;
                rom[at..at + 2].copy_from_slice(&word.to_le_bytes());
            }
        }
        fix_checksum(&mut rom).expect("fix checksum");

        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [
                {
                    "id": "tiles.quad",
                    "kind": "tiles",
                    "offset": "0x0800",
                    "length": 128,
                    "format": { "bpp": 4, "layout": "packed" }
                },
                {
                    "id": "pal.dual",
                    "kind": "palette",
                    "offset": "0x0900",
                    "length": 64,
                    "format": { "palette_format": "rgb444" }
                }
            ]
        })
        .to_string();

        // Linear 4bpp-packed, 4 tiles per row -> 32x8
        let png_lin = preview_asset_with_options_impl(
            &rom,
            &map,
            "tiles.quad",
            r#"{"pixel_format":"ws.tiles.4bpp-packed","tile_order":"linear","tiles_per_row":4,"palette_id":"pal.dual","palette_index":1}"#,
        )
        .expect("linear");
        assert_eq!(png_dims(&png_lin), (32, 8));

        // 1x2 -> 2 cells, 2 per row -> 16x16
        let png_1x2 = preview_asset_with_options_impl(
            &rom,
            &map,
            "tiles.quad",
            r#"{"pixel_format":"4bpp-packed","tile_order":"1x2","tiles_per_row":2}"#,
        )
        .expect("1x2");
        assert_eq!(png_dims(&png_1x2), (16, 16));

        // 2x2 and 2x2-col -> 1 cell of 16x16
        let png_2x2 = preview_asset_with_options_impl(
            &rom,
            &map,
            "tiles.quad",
            r#"{"pixel_format":"4bpp-packed","tile_order":"2x2","transparent_zero":true}"#,
        )
        .expect("2x2");
        assert_eq!(png_dims(&png_2x2), (16, 16));

        let png_2x2_col = preview_asset_with_options_impl(
            &rom,
            &map,
            "tiles.quad",
            r#"{"pixel_format":"4bpp-packed","tile_order":"2x2-col","transparent_zero":true}"#,
        )
        .expect("2x2-col");
        assert_eq!(png_dims(&png_2x2_col), (16, 16));
        assert_ne!(
            png_2x2, png_2x2_col,
            "2x2 and 2x2-col must arrange tiles differently"
        );

        // Verify transparent_zero sets alpha=0 on pixel (0,0) vs opaque when false
        let dec_trans =
            formatkit_image::decode_png_rgba(&png_2x2, 1024 * 1024).expect("decode trans png");
        assert_eq!(dec_trans.rgba[3], 0, "index 0 should have alpha=0");
        assert_eq!(dec_trans.rgba[7], 255, "index 1 should have alpha=255");

        // 1bpp, 2bpp-planar, 4bpp-planar format overrides all produce valid PNGs
        for fmt in ["1bpp", "ws.tiles.1bpp", "2bpp-planar", "4bpp-planar"] {
            let opts = json!({ "pixel_format": fmt, "tiles_per_row": 8 }).to_string();
            let png = preview_asset_with_options_impl(&rom, &map, "tiles.quad", &opts).expect(fmt);
            let (w, h) = png_dims(&png);
            assert!(w >= 8 && h >= 8);
        }
    }

    #[test]
    fn render_tilemap_composite_hflip_vflip_palettes_compressed_and_oob_clamp() {
        let mut rom = synthetic_rom();

        // Build 2 asymmetric 2bpp planar tiles (32 bytes):
        // Tile 0: only top-left pixel (0,0) = index 1 (row 0 bit 7 = 1 in plane 0)
        // Tile 1: only bottom-right pixel (7,7) = index 2 (row 7 bit 0 = 1 in plane 1)
        let mut tiles_raw = vec![0u8; 32];
        tiles_raw[0] = 0x80; // tile 0, row 0, plane 0 -> (0,0) = 1
        tiles_raw[16 + 15] = 0x01; // tile 1, row 7, plane 1 -> (7,7) = 2
        let tiles_lz = ws_compress::rle_77ee::encode(&tiles_raw).expect("encode tiles rle");

        // Build 2x2 tilemap (4 words = 8 bytes):
        // (0,0): tile 0, pal 0, normal        -> pixel (0,0) = pal0[1]
        // (1,0): tile 0, pal 1, hflip (0x4000)-> pixel (15,0) = pal1[1]
        // (0,1): tile 0, pal 0, vflip (0x8000)-> pixel (0,15) = pal0[1]
        // (1,1): tile 500 (OOB -> clamps to tile 1!), pal 1, normal -> pixel (15,15) = pal1[2]
        let words: [u16; 4] = [0x0000, 0x4000 | (1 << 9), 0x8000, 500 | (1 << 9)];
        let mut tm_raw = Vec::with_capacity(8);
        for w in words {
            tm_raw.extend_from_slice(&w.to_le_bytes());
        }
        let tm_lz = ws_compress::rle_77ee::encode(&tm_raw).expect("encode tm rle");

        // Palette 0 at 0x0a00: color 1 = pure red (0x0f00)
        // Palette 1 at 0x0a20: color 1 = pure green (0x00f0), color 2 = pure blue (0x000f)
        rom[0x0a00..0x0a40].fill(0);
        rom[0x0a02..0x0a04].copy_from_slice(&0x0f00u16.to_le_bytes()); // pal 0, idx 1 = red
        rom[0x0a22..0x0a24].copy_from_slice(&0x00f0u16.to_le_bytes()); // pal 1, idx 1 = green
        rom[0x0a24..0x0a26].copy_from_slice(&0x000fu16.to_le_bytes()); // pal 1, idx 2 = blue

        rom[0x0b00..0x0b00 + tiles_lz.len()].copy_from_slice(&tiles_lz);
        rom[0x0c00..0x0c00 + tm_lz.len()].copy_from_slice(&tm_lz);
        fix_checksum(&mut rom).expect("fix checksum");

        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [
                {
                    "id": "ts.lz",
                    "kind": "tiles",
                    "offset": "0x0b00",
                    "length": tiles_lz.len(),
                    "codec": "ws-rle-77ee",
                    "format": { "bpp": 2, "layout": "planar" }
                },
                {
                    "id": "tm.lz",
                    "kind": "tilemap",
                    "offset": "0x0c00",
                    "length": tm_lz.len(),
                    "codec": "ws-rle-77ee",
                    "format": { "width": 2, "height": 2 }
                },
                {
                    "id": "pal.2",
                    "kind": "palette",
                    "offset": "0x0a00",
                    "length": 64,
                    "format": { "palette_format": "rgb444" }
                }
            ]
        })
        .to_string();

        let png = render_tilemap_composite_impl(&rom, &map, "tm.lz", "ts.lz", Some("pal.2"), None)
            .expect("composite render");
        assert_eq!(png_dims(&png), (16, 16));
        let img = formatkit_image::decode_png_rgba(&png, 1024 * 1024).expect("decode");
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            [
                img.rgba[at],
                img.rgba[at + 1],
                img.rgba[at + 2],
                img.rgba[at + 3],
            ]
        };
        assert_eq!(px(0, 0), [255, 0, 0, 255], "(0,0) normal pal 0 red");
        assert_eq!(px(15, 0), [0, 255, 0, 255], "(15,0) hflip pal 1 green");
        assert_eq!(px(0, 15), [255, 0, 0, 255], "(0,15) vflip pal 0 red");
        assert_eq!(
            px(15, 15),
            [0, 0, 255, 255],
            "(15,15) OOB clamped to tile 1 pal 1 blue"
        );

        // Grayscale fallback when palette_id is None
        let png_gray = render_tilemap_composite_impl(
            &rom,
            &map,
            "tm.lz",
            "ts.lz",
            None,
            Some(r#"{"width_tiles":2,"height_tiles":2,"transparent_zero":true}"#),
        )
        .expect("grayscale composite");
        assert_eq!(png_dims(&png_gray), (16, 16));
    }

    #[test]
    fn render_tilemap_composite_bank1_tile_base_512_and_mono_ignores_bit13() {
        let mut rom = synthetic_rom();

        // 16 distinct 4bpp-packed tiles (512 bytes) at 0x1000: tile k filled with color index k.
        for k in 0..16usize {
            let byte = ((k as u8) << 4) | (k as u8);
            rom[0x1000 + k * 32..0x1000 + (k + 1) * 32].fill(byte);
        }
        // Palette at 0x1400: index 0 = black, index 5 = pure green (0x00f0), index 11 = pure blue (0x000f).
        rom[0x1400..0x1420].fill(0);
        rom[0x1400 + 5 * 2..0x1400 + 5 * 2 + 2].copy_from_slice(&0x00f0u16.to_le_bytes());
        rom[0x1400 + 11 * 2..0x1400 + 11 * 2 + 2].copy_from_slice(&0x000fu16.to_le_bytes());

        // 2x1 tilemap at 0x1500: bank-1 bit (bit 13 = 0x2000) set with low 9-bit indices 5 and 11.
        // In 4bpp color mode, VRAM tile indices are 512+5=517 and 512+11=523.
        // With tile_base=512, these must resolve to local tiles 5 and 11 (NOT collapse to tile 0).
        let bank1_words: [u16; 2] = [0x2005, 0x200b];
        rom[0x1500..0x1502].copy_from_slice(&bank1_words[0].to_le_bytes());
        rom[0x1502..0x1504].copy_from_slice(&bank1_words[1].to_le_bytes());

        // 520 2bpp-planar tiles (8320 bytes) at 0x2000:
        // tile 1 filled with index 1 (plane 0 = 0xff, plane 1 = 0x00),
        // tile 513 filled with index 2 (plane 0 = 0x00, plane 1 = 0xff).
        rom[0x2000..0x2000 + 520 * 16].fill(0);
        for row in 0..8usize {
            rom[0x2000 + 16 + row * 2] = 0xff; // tile 1 -> index 1
            rom[0x2000 + 513 * 16 + row * 2 + 1] = 0xff; // tile 513 -> index 2
        }
        // Palette at 0x1440: index 1 = red (0x0f00), index 2 = blue (0x000f).
        rom[0x1440..0x1460].fill(0);
        rom[0x1440 + 2..0x1440 + 4].copy_from_slice(&0x0f00u16.to_le_bytes());
        rom[0x1440 + 4..0x1440 + 6].copy_from_slice(&0x000fu16.to_le_bytes());
        // 1x1 mono tilemap at 0x1510 with unused bit 13 set (0x2001): must resolve to tile 1, not 513.
        rom[0x1510..0x1512].copy_from_slice(&0x2001u16.to_le_bytes());

        fix_checksum(&mut rom).expect("fix checksum");
        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [
                {
                    "id": "ts.bank1",
                    "kind": "tiles",
                    "offset": "0x1000",
                    "length": 512,
                    "format": { "bpp": 4, "layout": "packed" }
                },
                {
                    "id": "tm.bank1",
                    "kind": "tilemap",
                    "offset": "0x1500",
                    "length": 4,
                    "format": { "width": 2, "height": 1 }
                },
                {
                    "id": "pal.bank1",
                    "kind": "palette",
                    "offset": "0x1400",
                    "length": 32,
                    "format": { "palette_format": "rgb444" }
                },
                {
                    "id": "ts.mono",
                    "kind": "tiles",
                    "offset": "0x2000",
                    "length": 520 * 16,
                    "format": { "bpp": 2, "layout": "planar" }
                },
                {
                    "id": "tm.mono",
                    "kind": "tilemap",
                    "offset": "0x1510",
                    "length": 2,
                    "format": { "width": 1, "height": 1 }
                },
                {
                    "id": "pal.mono",
                    "kind": "palette",
                    "offset": "0x1440",
                    "length": 32,
                    "format": { "palette_format": "rgb444" }
                }
            ]
        })
        .to_string();

        // Bank-1 4bpp with tile_base = 512 and tiles.len() = 16
        let png = render_tilemap_composite_impl(
            &rom,
            &map,
            "tm.bank1",
            "ts.bank1",
            Some("pal.bank1"),
            Some(r#"{"tile_base":512}"#),
        )
        .expect("bank-1 composite");
        assert_eq!(png_dims(&png), (16, 8));
        let img = formatkit_image::decode_png_rgba(&png, 1024 * 1024).expect("decode bank-1");
        assert_eq!(
            &img.rgba[0..4],
            &[0, 255, 0, 255],
            "cell 0 must render tile 5 (green)"
        );
        let cell1_at = 8 * 4;
        assert_eq!(
            &img.rgba[cell1_at..cell1_at + 4],
            &[0, 0, 255, 255],
            "cell 1 must render tile 11 (blue)"
        );

        // Mono 2bpp (> 512 tiles) ignores unused bit 13
        let png_mono =
            render_tilemap_composite_impl(&rom, &map, "tm.mono", "ts.mono", Some("pal.mono"), None)
                .expect("mono composite");
        assert_eq!(png_dims(&png_mono), (8, 8));
        let img_mono =
            formatkit_image::decode_png_rgba(&png_mono, 1024 * 1024).expect("decode mono");
        assert_eq!(
            &img_mono.rgba[0..4],
            &[255, 0, 0, 255],
            "mono map must ignore bit 13 and render tile 1 (red), not tile 513 (blue)"
        );
    }

    #[test]
    fn preview_asset_with_options_preserves_16x16_font_layout() {
        let mut rom = synthetic_rom();
        // Two 16x16 (2x2 tiles, column-major, 1bpp) glyphs at 0x1600 (2 * 4 * 8 = 64 bytes).
        // Give each sub-tile a distinct byte pattern so linear/row-major garbling is caught.
        for tile in 0..8usize {
            for row in 0..8usize {
                rom[0x1600 + tile * 8 + row] = ((tile as u8 + 1) << 4) | (row as u8);
            }
        }
        fix_checksum(&mut rom).expect("fix checksum");

        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [
                {
                    "id": "font.16x16",
                    "kind": "font",
                    "offset": "0x1600",
                    "length": 64,
                    "format": {
                        "bpp": 1,
                        "count": 2,
                        "tiles_wide": 2,
                        "tiles_high": 2,
                        "order": "column",
                        "width": 2
                    }
                },
                {
                    "id": "pal.sample",
                    "kind": "palette",
                    "offset": "0x0200",
                    "length": 32,
                    "format": { "palette_format": "rgb444" }
                }
            ]
        })
        .to_string();

        let base = preview_asset_impl(&rom, &map, "font.16x16", None, None, None)
            .expect("preview_asset font");
        let PreviewOutput::Image {
            width: base_w,
            height: base_h,
            rgba: base_rgba,
        } = base
        else {
            panic!("expected image preview for font");
        };
        assert_eq!((base_w, base_h), (32, 16));

        let opt_png = preview_asset_with_options_impl(&rom, &map, "font.16x16", "{}")
            .expect("preview_asset_with_options font");
        let opt_img = formatkit_image::decode_png_rgba(&opt_png, 1024 * 1024).expect("decode font");
        assert_eq!((opt_img.width, opt_img.height), (base_w, base_h));
        assert_eq!(
            opt_img.rgba, base_rgba,
            "preview_asset_with_options with {{}} must match preview_asset for 16x16 column-order font"
        );

        // Passing tiles_per_row and palette_id still delegates cleanly to font renderer
        let opt_col1 = preview_asset_with_options_impl(
            &rom,
            &map,
            "font.16x16",
            r#"{"tiles_per_row":1,"palette_id":"pal.sample"}"#,
        )
        .expect("font with tiles_per_row and palette_id");
        assert_eq!(png_dims(&opt_col1), (16, 32));
    }

    #[test]
    fn preview_asset_with_options_tilemap_accepts_transparent_zero_and_palette_overrides() {
        let mut rom = synthetic_rom();
        // 1 2bpp-planar tile at 0x1700: pixel (0,0) = 0, pixel (1,0) = 1 (bit 6 of plane 0).
        rom[0x1700..0x1710].fill(0);
        rom[0x1700] = 0x40;
        // 1x1 tilemap at 0x1720: tile 0, pal 0.
        rom[0x1720..0x1722].copy_from_slice(&0x0000u16.to_le_bytes());
        // Alternate dual palette at 0x1740: pal 0 idx 1 = red, pal 1 idx 1 = green.
        rom[0x1740..0x1780].fill(0);
        rom[0x1740 + 2..0x1740 + 4].copy_from_slice(&0x0f00u16.to_le_bytes());
        rom[0x1760 + 2..0x1760 + 4].copy_from_slice(&0x00f0u16.to_le_bytes());
        fix_checksum(&mut rom).expect("fix checksum");

        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [
                {
                    "id": "ts.tm",
                    "kind": "tiles",
                    "offset": "0x1700",
                    "length": 16,
                    "format": { "bpp": 2, "layout": "planar" }
                },
                {
                    "id": "tm.mapped",
                    "kind": "tilemap",
                    "offset": "0x1720",
                    "length": 2,
                    "format": { "width": 1, "height": 1 },
                    "relations": {
                        "tiles": [{ "id": "ts.tm", "at": 0 }]
                    }
                },
                {
                    "id": "pal.alt",
                    "kind": "palette",
                    "offset": "0x1740",
                    "length": 64,
                    "format": { "palette_format": "rgb444" }
                }
            ]
        })
        .to_string();

        let png = preview_asset_with_options_impl(
            &rom,
            &map,
            "tm.mapped",
            r#"{"transparent_zero":true,"palette_id":"pal.alt","palette_index":1}"#,
        )
        .expect("tilemap with transparent_zero and palette override");
        assert_eq!(png_dims(&png), (8, 8));
        let img = formatkit_image::decode_png_rgba(&png, 1024 * 1024).expect("decode tm");
        assert_eq!(img.rgba[3], 0, "index 0 pixel should be transparent");
        assert_eq!(
            &img.rgba[4..8],
            &[0, 255, 0, 255],
            "index 1 pixel should use pal.alt index 1 (green)"
        );
    }

    #[test]
    fn preview_asset_with_options_2x2_clamps_width_to_max_tiles_dim() {
        let mut rom = synthetic_rom();
        // 512 2bpp tiles (8192 bytes) at 0x2000 -> 128 2x2 cells.
        rom[0x2000..0x4000].fill(0xaa);
        fix_checksum(&mut rom).expect("fix checksum");
        let sha = sha256_hex(&rom);
        let map = json!({
            "schema": "swankit-asset-map/1",
            "rom": { "sha256": sha, "size": rom.len() },
            "assets": [{
                "id": "ts.many",
                "kind": "tiles",
                "offset": "0x2000",
                "length": 8192,
                "format": { "bpp": 2, "layout": "planar" }
            }]
        })
        .to_string();

        let png = preview_asset_with_options_impl(
            &rom,
            &map,
            "ts.many",
            r#"{"tile_order":"2x2","tiles_per_row":128}"#,
        )
        .expect("2x2 clamped width");
        let (w, h) = png_dims(&png);
        assert_eq!(
            w,
            MAX_TILES_DIM * 8,
            "width must clamp to MAX_TILES_DIM * 8"
        );
        assert_eq!(h, 32, "128 2x2 cells at 64 cells/row => 2 rows => 32px");
    }

    #[test]
    fn sound_preview_discovers_and_renders_far_psg_driver() {
        let mut rom = vec![0u8; 0x20000];
        let pitch_off: u16 = 0x0800;
        let pitch_file = 0x10000 + usize::from(pitch_off);
        let prefix: [u8; 16] = [
            0x23, 0x01, 0x7e, 0x01, 0xd0, 0x01, 0x31, 0x02, 0x88, 0x02, 0xd4, 0x02, 0x29, 0x03,
            0x65, 0x03,
        ];
        rom[pitch_file..pitch_file + 16].copy_from_slice(&prefix);
        for i in 8..88usize {
            let val = (0x0380u16 + (i as u16) * 8).min(0x07f4);
            rom[pitch_file + i * 2..pitch_file + i * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        let tempo_sig: [u8; 9] = [0xd1, 0xe8, 0x05, 0x98, 0x3a, 0x33, 0xd2, 0xf7, 0xf3];
        rom[pitch_file + 0x04a0..pitch_file + 0x04a0 + 9].copy_from_slice(&tempo_sig);

        let set_bgm_off = pitch_off.wrapping_add(0x00ca);
        rom[0x12000..0x1200b].copy_from_slice(&[
            0xb8,
            0x00,
            0x02,
            0xbb,
            0x00,
            0xe0,
            0x9a,
            set_bgm_off as u8,
            (set_bgm_off >> 8) as u8,
            0x00,
            0xf0,
        ]);
        for i in 0..8usize {
            rom[0x50 + i] = 0xff;
        }
        rom[0x200..0x204].copy_from_slice(&[0x04, 0x02, 0x00, 0xe0]);
        rom[0x204..0x20a].copy_from_slice(&[0x06, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let seq: &[u8] = &[
            0xf1, 0x78, 0xf2, 0x50, 0x00, 0xf0, 0xee, 0x24, 0x10, 0x0c, 0xff,
        ];
        rom[0x20a..0x20a + seq.len()].copy_from_slice(seq);

        let report = discover_rom_sound(&rom).expect("far-psg discovery");
        assert_eq!(report.driver, "ws.sound.far-psg");
        assert_eq!(report.tracks.len(), 1);
        assert_eq!(report.tracks[0].kind, "bgm");

        let wav = render_rom_track_wav(&rom, 0, 2.0).expect("far-psg WAV render");
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");

        let wav_faded = render_sound_track_wav_with_options_impl(&rom, 0, 2.0, 0.25, 0x0F)
            .expect("far-psg WAV render with fade");
        assert!(wav_faded.len() > 44);
        let samples_faded: Vec<i16> = wav_faded[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(&samples_faded[samples_faded.len() - 2..], &[0, 0]);

        let wav_muted = render_sound_track_wav_with_options_impl(&rom, 0, 1.0, 0.0, 0x00)
            .expect("far-psg muted WAV render");
        assert!(wav_muted[44..].iter().all(|&b| b == 0));
    }

    #[test]
    fn preview_asset_renders_script_sjis_as_utf8_text() {
        let mut rom = synthetic_rom();
        let mut script = Vec::new();
        script.extend_from_slice(&[0x01, 0x05]);
        script.extend_from_slice(&[0x82, 0xA0, 0x82, 0xA2, 0x82, 0xA4]); // あいう
        script.extend_from_slice(&[0x0D, 0x0A]);
        script.extend_from_slice(&[0x82, 0xA6, 0x82, 0xA8]); // えお
        script.push(0x00);
        let off = 0x0600usize;
        rom[off..off + script.len()].copy_from_slice(&script);
        let _ = ws_assets::fix_checksum(&mut rom).expect("checksum");

        let map = serde_json::json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": ws_assets::sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [{
                "id": "script.sample",
                "offset": off,
                "size": script.len(),
                "status": "mapped",
                "format_id": "ws.text.script-sjis",
                "mapping": {
                    "kind": "opaque",
                    "opaque_class": "script",
                    "params": {
                        "line_break": [13, 10],
                        "terminators": [[0]]
                    }
                }
            }]
        })
        .to_string();

        let out = preview_asset_impl(&rom, &map, "script.sample", None, None, None)
            .expect("script-sjis preview");
        assert_eq!(
            out,
            PreviewOutput::Text {
                text: "<0x01><0x05>あいう\nえお<0x00>".to_owned()
            }
        );
    }

    #[test]
    fn replace_asset_with_kind_encodes_png_text_and_chains_updated_map_json() {
        let mut rom = synthetic_rom();

        // 1. Tiles asset (2bpp planar, 2 tiles = 32 bytes at 0x0400)
        let tiles_off = 0x0400usize;
        let orig_tiles = [0x00u8; 32];
        rom[tiles_off..tiles_off + 32].copy_from_slice(&orig_tiles);

        // 2. script-sjis text asset at 0x0600
        let mut script = Vec::new();
        script.extend_from_slice(&[0x01, 0x05]);
        script.extend_from_slice(&[0x82, 0xA0, 0x82, 0xA2, 0x82, 0xA4, 0x82, 0xA6]); // あいうえ
        script.push(0x00);
        let script_off = 0x0600usize;
        rom[script_off..script_off + script.len()].copy_from_slice(&script);

        let _ = ws_assets::fix_checksum(&mut rom).expect("checksum");

        let map_json = serde_json::json!({
            "schema": "formatkit.asset-map.v1",
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": ws_assets::sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "tiles.two",
                    "offset": tiles_off,
                    "size": 32,
                    "status": "mapped",
                    "format_id": "ws.gfx.tiles.2bpp-planar",
                    "mapping": {
                        "kind": "raw-image",
                        "inner_format": "tiles",
                        "params": { "bpp": 2, "layout": "planar" }
                    }
                },
                {
                    "id": "script.dialogue",
                    "offset": script_off,
                    "size": script.len(),
                    "status": "mapped",
                    "format_id": "ws.text.script-sjis",
                    "mapping": {
                        "kind": "opaque",
                        "opaque_class": "script",
                        "params": {
                            "terminators": [[0]]
                        }
                    }
                }
            ]
        })
        .to_string();

        // Build a real 128x8 PNG (matching ws-assets' default 16-column extracted sheet)
        // where tile 0 is solid black (index 3), tile 1 is solid white (index 0), and
        // unused sheet padding columns 2..16 remain transparent.
        let mut rgba = vec![0u8; 128 * 8 * 4];
        for y in 0..8usize {
            for x in 0..8usize {
                let p0 = (y * 128 + x) * 4;
                rgba[p0] = 0;
                rgba[p0 + 1] = 0;
                rgba[p0 + 2] = 0;
                rgba[p0 + 3] = 255;

                let p1 = (y * 128 + 8 + x) * 4;
                rgba[p1] = 255;
                rgba[p1 + 1] = 255;
                rgba[p1 + 2] = 255;
                rgba[p1 + 3] = 255;
            }
        }
        let img = Image {
            width: 128,
            height: 8,
            rgba,
        };
        let png_bytes = encode_rgba_png(&img).expect("encode test png");
        assert_eq!(&png_bytes[0..4], b"\x89PNG");

        // Step 1: Replace tiles via input_kind = "png"
        let step1 = replace_asset_with_kind_impl(&rom, &map_json, "tiles.two", "png", &png_bytes)
            .expect("png replace");
        // Must NOT write raw PNG header bytes into the ROM
        assert_ne!(&step1.patched_rom[tiles_off..tiles_off + 4], b"\x89PNG");
        // Tile 0 should be all index 3 (both planes 0xFF), tile 1 all index 0 (0x00)
        assert!(step1.patched_rom[tiles_off..tiles_off + 16]
            .iter()
            .all(|&b| b == 0xFF));
        assert!(step1.patched_rom[tiles_off + 16..tiles_off + 32]
            .iter()
            .all(|&b| b == 0x00));
        assert_eq!(
            apply_ips_impl(&rom, &step1.ips_patch).expect("apply step1 ips"),
            step1.patched_rom
        );

        // Verify updated_map_json is valid formatkit.asset-map.v1 JSON
        let updated_v1: Value =
            serde_json::from_str(&step1.updated_map_json).expect("valid updated map json");
        assert_eq!(updated_v1["schema"], "formatkit.asset-map.v1");

        // Step 2: Chain (step1.patched_rom, step1.updated_map_json) into a second
        // replace_asset_with_kind call with input_kind = "text" (Japanese Shift-JIS + <0x01> opcodes)
        let new_script_utf8 = "<0x01><0x05>ここには<0x00>";
        let step2 = replace_asset_with_kind_impl(
            &step1.patched_rom,
            &step1.updated_map_json,
            "script.dialogue",
            "text",
            new_script_utf8.as_bytes(),
        )
        .expect("chained text replace");

        // Must NOT write raw UTF-8 bytes of "ここには"
        let written = &step2.patched_rom[script_off..script_off + script.len()];
        assert_ne!(written, new_script_utf8.as_bytes());
        // Expected CP932 bytes: 01 05 + こ(82 B1) こ(82 B1) に(82 C9) は(82 CD) + 00
        assert_eq!(
            written,
            &[0x01, 0x05, 0x82, 0xB1, 0x82, 0xB1, 0x82, 0xC9, 0x82, 0xCD, 0x00]
        );
        // Previewing the chained ROM + map decodes back cleanly
        let preview = preview_asset_impl(
            &step2.patched_rom,
            &step2.updated_map_json,
            "script.dialogue",
            None,
            None,
            None,
        )
        .expect("preview after chained text replace");
        assert_eq!(
            preview,
            PreviewOutput::Text {
                text: "<0x01><0x05>ここには<0x00>".to_owned()
            }
        );
    }

    #[test]
    fn edit_save_succeeds_on_checksumless_definitions() {
        // Buffers_Evolution_Japan (2048 B EEPROM, entry.fix = refuse_repair / no checksum)
        let mut be = vec![0u8; 2048];
        be[0] = 0x01; // course_clear_mask_lo
        let edited_be = edit_save_impl(
            &be,
            "Buffers_Evolution_Japan",
            r#"[{"name":"course_clear_mask_lo","value":7}]"#,
        )
        .expect("edit Buffers_Evolution_Japan without checksum");
        assert_eq!(u16::from_le_bytes([edited_be[0], edited_be[1]]), 7);

        // GunPey_Japan (2048 B EEPROM, entry.fix = refuse_repair / no checksum)
        let mut gp = vec![0u8; 2048];
        gp[0] = 0x01;
        gp[1] = 0x51;
        let edited_gp = edit_save_impl(
            &gp,
            "GunPey_Japan",
            r#"[{"name":"puzzle_best_no","value":12}]"#,
        )
        .expect("edit GunPey_Japan without checksum");
        assert_eq!(edited_gp[18], 12);
    }

    #[test]
    fn inspect_and_edit_save_expose_checks_ok_repair_supported_and_hex_bytes() {
        let ctx = DecodeContext::default();
        // Verify repair_supported is false on a checksum-less definition and true on a repairable one.
        let formats = ws_saves::formats().expect("formats");
        let no_repair_fmt = formats
            .iter()
            .find(|f| !f.repair_supported())
            .expect("at least one checksum-less definition");
        let repair_fmt = formats
            .iter()
            .find(|f| f.repair_supported())
            .expect("at least one repairable definition");
        assert!(!no_repair_fmt.repair_supported());
        assert!(repair_fmt.repair_supported());

        // Inspect a zero-filled image against the checksum-less definition.
        let size = no_repair_fmt.definition()["media"][0]["sizes"][0]
            .as_u64()
            .expect("declared media size") as usize;
        let zero_img = vec![0u8; size];
        let inspected: Value = serde_json::from_str(
            &inspect_save_impl(&zero_img, Some(&no_repair_fmt.id)).expect("inspect"),
        )
        .unwrap();
        assert_eq!(inspected["repair_supported"], json!(false));
        assert!(inspected["checks_ok"].is_boolean());
        for (i, field) in inspected["fields"].as_array().unwrap().iter().enumerate() {
            assert_eq!(field["index"], json!(i));
        }
        // Empty-edit repair request on a checksum-less definition is refused.
        assert!(edit_save_impl(&zero_img, &no_repair_fmt.id, "[]").is_err());

        // Test hex-string parsing for bytes fields.
        assert_eq!(parse_hex_bytes("01 02 ff").unwrap(), vec![0x01, 0x02, 0xFF]);
        assert_eq!(parse_hex_bytes("0102ff").unwrap(), vec![0x01, 0x02, 0xFF]);
        assert_eq!(
            parse_hex_bytes("0x0a, 0x0B: 0x0c").unwrap(),
            vec![0x0A, 0x0B, 0x0C]
        );
        assert!(parse_hex_bytes("010").is_err());

        // Find a definition with a bytes field and a valid save image (by repairing a zero image).
        let bytes_test = formats.iter().find_map(|f| {
            if !f.repair_supported() {
                return None;
            }
            let sz = f.definition()["media"][0]["sizes"][0].as_u64()? as usize;
            let mut img = vec![0u8; sz];
            f.fix_with_context(&mut img, "save.bin", &ctx).ok()?;
            f.recognize_with_context(&img, "save.bin", &ctx)
                .ok()?
                .as_ref()?;
            let (idx, fld) = f
                .fields
                .iter()
                .enumerate()
                .find(|(_, fld)| !is_scalar_save_field(fld) && (1..=8).contains(&fld.size))?;
            // Ensure editing to a simple non-zero byte pattern passes constraints.
            let candidate_bytes: Vec<u8> = (1..=fld.size as u8).collect();
            let candidate_val =
                Value::Array(candidate_bytes.iter().copied().map(Value::from).collect());
            if f.validate_field_value(idx, &candidate_val).is_err() {
                return None;
            }
            let mut probe = img.clone();
            f.set_field(&mut probe, idx, &candidate_val).ok()?;
            f.fix_with_context(&mut probe, "save.bin", &ctx).ok()?;
            f.recognize_with_context(&probe, "save.bin", &ctx)
                .ok()?
                .as_ref()?;
            if f.fields[idx].read(&probe).ok()? != candidate_val {
                return None;
            }
            Some((f, img, idx, candidate_bytes))
        });

        if let Some((fmt, img, idx, expected_bytes)) = bytes_test {
            let hex_spaced = expected_bytes
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            let edits = json!([{ "index": idx, "value": hex_spaced }]).to_string();
            let patched = edit_save_impl(&img, &fmt.id, &edits).expect("edit bytes via hex");
            let read_back = fmt.fields[idx].read(&patched).expect("read back");
            let expected_json: Value = expected_bytes.into_iter().map(Value::from).collect();
            assert_eq!(read_back, expected_json);
        }
    }

    #[test]
    fn replace_asset_with_kind_preserves_non_mapped_entries_and_english_script_sjis() {
        use std::collections::BTreeMap;
        use ws_assets::formatkit::{
            AssetMapValue, FormatkitAssetMapV1, FormatkitEntry, FormatkitFingerprint,
            FormatkitMapping, FormatkitMappingKind, FormatkitMedia, FormatkitMediaKind,
            FormatkitOpaqueClass, FormatkitStatus, FORMATKIT_SCHEMA, FORMATKIT_SCHEMA_VERSION,
        };

        let mut rom = vec![0xFFu8; 64 * 1024];
        let offset = 0x1000usize;
        let jp_bytes = formatkit_core::text::encode_cp932("こんにちは世界！").unwrap();
        let mut payload = vec![0x01, 0x05];
        payload.extend_from_slice(&jp_bytes);
        payload.push(0x00);
        rom[offset..offset + payload.len()].copy_from_slice(&payload);
        ws_assets::fix_checksum(&mut rom).unwrap();

        let mut params = BTreeMap::new();
        params.insert(
            "format".into(),
            AssetMapValue::from_json(&json!({
                "text_format": "script-sjis",
                "terminators": [[0]]
            })),
        );

        let doc = FormatkitAssetMapV1 {
            schema: FORMATKIT_SCHEMA.into(),
            schema_version: FORMATKIT_SCHEMA_VERSION,
            kit: "swankit".into(),
            media: FormatkitMedia {
                kind: FormatkitMediaKind::FlatRom,
                fingerprint: FormatkitFingerprint {
                    rom_sha256: Some(ws_assets::sha256_hex(&rom)),
                    pvd_sha256: None,
                    main_exe_sha256: None,
                },
                total_bytes: Some(rom.len() as u64),
                file_count: None,
            },
            free_space: Vec::new(),
            shared: None,
            entries: vec![
                FormatkitEntry {
                    id: "dialogue_0".into(),
                    path: None,
                    offset: Some(offset as u64),
                    lba: None,
                    size: payload.len() as u64,
                    reserved_capacity: None,
                    sha256: Some(ws_assets::sha256_hex(&payload)),
                    status: FormatkitStatus::Mapped,
                    format_id: Some("ws.text.script-sjis".into()),
                    entropy: Some(ws_assets::shannon_entropy(&payload)),
                    code_refs: None,
                    references: Vec::new(),
                    mapping: Some(FormatkitMapping {
                        kind: FormatkitMappingKind::Opaque,
                        schema_ref: None,
                        params: Some(params),
                        paired_with: None,
                        relations: Default::default(),
                        inner_format: Some("text".into()),
                        codec: None,
                        opaque_class: Some(FormatkitOpaqueClass::Script),
                        evidence: None,
                        notes: None,
                    }),
                    verified: Some(true),
                },
                FormatkitEntry {
                    id: "research_identified_0".into(),
                    path: None,
                    offset: Some(0x2000),
                    lba: None,
                    size: 64,
                    reserved_capacity: None,
                    sha256: None,
                    status: FormatkitStatus::Identified,
                    format_id: None,
                    entropy: None,
                    code_refs: None,
                    references: Vec::new(),
                    mapping: None,
                    verified: None,
                },
                FormatkitEntry {
                    id: "research_unknown_0".into(),
                    path: None,
                    offset: Some(0x3000),
                    lba: None,
                    size: 128,
                    reserved_capacity: None,
                    sha256: None,
                    status: FormatkitStatus::Unknown,
                    format_id: None,
                    entropy: None,
                    code_refs: None,
                    references: Vec::new(),
                    mapping: None,
                    verified: None,
                },
            ],
        };
        let map_json = serde_json::to_string(&doc).unwrap();

        let en_text = "<0x01><0x05>Hello!<0x00>";
        let out =
            replace_asset_with_kind_impl(&rom, &map_json, "dialogue_0", "text", en_text.as_bytes())
                .expect("replace JP script-sjis with shorter ASCII English");

        let updated: FormatkitAssetMapV1 =
            serde_json::from_str(&out.updated_map_json).expect("parse updated_map_json");
        assert_eq!(updated.entries.len(), 3);
        assert_eq!(updated.entries[1].id, "research_identified_0");
        assert_eq!(updated.entries[1].status, FormatkitStatus::Identified);
        assert_eq!(updated.entries[2].id, "research_unknown_0");
        assert_eq!(updated.entries[2].status, FormatkitStatus::Unknown);
        assert_eq!(
            updated.entries[0].reserved_capacity,
            Some(payload.len() as u64)
        );
        assert!(updated.entries[0].size < payload.len() as u64);

        // Previewing the patched ROM with the updated map returns the exact English text.
        let preview = preview_asset_impl(
            &out.patched_rom,
            &out.updated_map_json,
            "dialogue_0",
            None,
            None,
            None,
        )
        .expect("preview EN after replace");
        assert_eq!(
            preview,
            PreviewOutput::Text {
                text: en_text.to_owned()
            }
        );
    }

    #[test]
    fn rgb444_4color_palette_preview_tiles_and_replace_round_trip() {
        let mut rom = vec![0xffu8; 0x10000];
        // 20 x 8B = 160B (> 16 hardware slots)
        let mut pal_bytes = Vec::with_capacity(20 * 8);
        for p in 0..20u16 {
            let c1 = if p == 18 { 0x50f0u16 } else { 0x0f00u16 }; // green with hi_nibble=5 on palette 18
            for w in [0x0000u16, c1, 0x000fu16, 0x0fffu16] {
                pal_bytes.extend_from_slice(&w.to_le_bytes());
            }
        }
        let pal_off = 0x200usize;
        rom[pal_off..pal_off + pal_bytes.len()].copy_from_slice(&pal_bytes);
        let tile_off = 0x400usize;
        let mut tile = vec![0u8; 16];
        tile[0] = 0xff; // row 0 pixel index 1
        rom[tile_off..tile_off + 16].copy_from_slice(&tile);
        let _ = ws_assets::fix_checksum(&mut rom).unwrap();

        let map_json = serde_json::json!({
            "schema": ws_assets::FORMATKIT_SCHEMA,
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [
                {
                    "id": "pal4",
                    "offset": pal_off,
                    "size": pal_bytes.len(),
                    "sha256": sha256_hex(&pal_bytes),
                    "status": "mapped",
                    "format_id": "ws.palette.rgb444-4color",
                    "mapping": { "kind": "raw-image" }
                },
                {
                    "id": "tiles2",
                    "offset": tile_off,
                    "size": 16,
                    "sha256": sha256_hex(&tile),
                    "status": "mapped",
                    "format_id": "ws.tiles.2bpp-planar",
                    "mapping": {
                        "kind": "raw-image",
                        "paired_with": "pal4",
                        "params": { "palette_index": 18, "width": 1 }
                    }
                }
            ]
        })
        .to_string();

        // Preview palette renders 4-color rows (32 x 20*8).
        let pal_prev = preview_asset_impl(&rom, &map_json, "pal4", None, None, None).unwrap();
        let (pw, ph, mut rgba) = match pal_prev {
            PreviewOutput::Image {
                width,
                height,
                rgba,
            } => (width, height, rgba),
            other => panic!("expected image preview for pal4, got {other:?}"),
        };
        assert_eq!((pw, ph), (32, 20 * 8));

        // Preview 2bpp tile with palette_index 18 uses green [0, 255, 0, 255].
        let tile_prev = preview_asset_impl(&rom, &map_json, "tiles2", None, None, None).unwrap();
        match tile_prev {
            PreviewOutput::Image { rgba: t_rgba, .. } => {
                assert_eq!(&t_rgba[0..4], &[0, 255, 0, 255]);
            }
            other => panic!("expected image preview for tiles2, got {other:?}"),
        }

        // Replace pal4 via PNG swatch, changing palette 18 color 1 to blue [0, 0, 255, 255].
        for dy in 0..8usize {
            for dx in 0..8usize {
                let p = ((18 * 8 + dy) * 32 + (8 + dx)) * 4;
                rgba[p..p + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let img = formatkit_core::Image::try_new(pw, ph, rgba).unwrap();
        let png = encode_rgba_png(&img).unwrap();
        let out = replace_asset_with_kind_impl(&rom, &map_json, "pal4", "png", &png).unwrap();
        let word_off = pal_off + 18 * 8 + 2;
        assert_eq!(
            u16::from_le_bytes([out.patched_rom[word_off], out.patched_rom[word_off + 1]]),
            0x500f
        );
    }

    #[test]
    fn ws_data_schema_preview_json_and_replace_round_trip() {
        let mut rom = synthetic_rom();
        let off = 0x500usize;
        let raw_table: [u8; 8] = [1, 0xAA, 10, 0, 2, 0xBB, 25, 0];
        rom[off..off + raw_table.len()].copy_from_slice(&raw_table);
        let _ = ws_assets::fix_checksum(&mut rom).unwrap();

        let schema = serde_json::json!({
            "schema_version": "formatkit.schema/1",
            "id": "synthetic.wasm_table",
            "endian": "little",
            "coverage": "sparse",
            "body": {
                "kind": "record_table",
                "stride": 4,
                "count": { "kind": "fixed", "count": 2 },
                "fields": [
                    { "name": "id", "offset": 0, "field_type": { "kind": "u8" } },
                    { "name": "power", "offset": 2, "field_type": { "kind": "u16" } }
                ]
            }
        });
        let map_json = serde_json::json!({
            "schema": ws_assets::FORMATKIT_SCHEMA,
            "schema_version": 1,
            "kit": "swankit",
            "media": {
                "kind": "flat-rom",
                "fingerprint": { "rom_sha256": sha256_hex(&rom) },
                "total_bytes": rom.len()
            },
            "entries": [{
                "id": "stats",
                "offset": off,
                "size": raw_table.len(),
                "sha256": sha256_hex(&raw_table),
                "status": "mapped",
                "format_id": "ws.data.schema",
                "mapping": {
                    "kind": "exe-indexed",
                    "params": { "schema": schema }
                }
            }]
        })
        .to_string();

        // Preview returns structured JSON.
        let prev = preview_asset_impl(&rom, &map_json, "stats", None, None, None).unwrap();
        match prev {
            PreviewOutput::Json {
                schema_id,
                json,
                format_id,
            } => {
                assert_eq!(schema_id, "synthetic.wasm_table");
                assert_eq!(format_id, "ws.data.schema");
                let parsed: Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["rows"][0]["power"], 10);
                assert_eq!(parsed["rows"][1]["power"], 25);
            }
            other => panic!("expected PreviewOutput::Json, got {other:?}"),
        }

        // Replace via JSON edit list patches power, conserves 0xAA/0xBB, updates map.
        let edits = serde_json::json!([{ "path": "rows[1].power", "value": 99 }]).to_string();
        let out = replace_asset_with_kind_impl(&rom, &map_json, "stats", "json", edits.as_bytes())
            .unwrap();
        assert_eq!(out.patched_rom[off + 1], 0xAA);
        assert_eq!(out.patched_rom[off + 5], 0xBB);
        assert_eq!(
            u16::from_le_bytes([out.patched_rom[off + 6], out.patched_rom[off + 7]]),
            99
        );
        let prev2 = preview_asset_impl(
            &out.patched_rom,
            &out.updated_map_json,
            "stats",
            None,
            None,
            None,
        )
        .unwrap();
        match prev2 {
            PreviewOutput::Json { json, .. } => {
                let parsed: Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["rows"][1]["power"], 99);
            }
            other => panic!("expected PreviewOutput::Json after replace, got {other:?}"),
        }
    }

    #[test]
    fn wasm_apply_patch_supports_ips_and_bps_and_apply_code_mods_fixes_checksum() {
        let mut rom = vec![0u8; ws_rom::MIN_ROM_SIZE];
        rom[0x0100..0x0104].copy_from_slice(&[0x74, 0x05, 0x90, 0xC3]);
        ws_assets::fix_checksum(&mut rom).unwrap();

        // BPS1 patch via apply_patch_impl
        let mut bps_target = rom.clone();
        bps_target[0x0120..0x0124].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let bps = ws_patch::bps::BpsPatch::create(&rom, &bps_target, None);
        let applied_bps = apply_patch_impl(&rom, &bps).unwrap();
        assert_eq!(applied_bps, bps_target);

        // IPS patch via apply_patch_impl
        let ips = ws_patch::create(&rom, &bps_target).unwrap();
        let applied_ips = apply_patch_impl(&rom, &ips).unwrap();
        assert_eq!(applied_ips, bps_target);

        // Raw code mods via apply_code_mods_impl
        let mods_json = serde_json::json!({
            "code_mods": [{
                "label": "nop_check",
                "offset": "0x0100",
                "bytes": "90 90",
                "expected": "74 05"
            }]
        })
        .to_string();
        let out = apply_code_mods_impl(&rom, &mods_json).unwrap();
        assert_eq!(&out.patched_rom[0x0100..0x0102], &[0x90, 0x90]);
        assert_eq!(out.code_mods_applied.len(), 1);
        let n = out.patched_rom.len() - 2;
        assert_eq!(
            u16::from_le_bytes([out.patched_rom[n], out.patched_rom[n + 1]]),
            out.checksum
        );
        // IPS diff reproduces patched_rom from rom.
        assert_eq!(
            apply_ips_impl(&rom, &out.ips_patch).unwrap(),
            out.patched_rom
        );

        // "hunks" and "name" aliases are accepted.
        let hunks_json = serde_json::json!({
            "hunks": [{
                "name": "hunk_alias",
                "offset": "0x0100",
                "bytes": "90 90",
                "expected": "74 05"
            }]
        })
        .to_string();
        let out_hunks = apply_code_mods_impl(&rom, &hunks_json).unwrap();
        assert_eq!(out_hunks.code_mods_applied[0].label, "hunk_alias");
        assert_eq!(&out_hunks.patched_rom[0x0100..0x0102], &[0x90, 0x90]);

        // Wrapped manifest with unrecognized key or empty array returns a clear error.
        let err_unknown = apply_code_mods_impl(
            &rom,
            &serde_json::json!({ "unknown": [{ "offset": "0x0100", "bytes": "90" }] }).to_string(),
        )
        .unwrap_err();
        assert!(
            err_unknown.contains("specifies no code_mods"),
            "unexpected error: {err_unknown}"
        );
        let err_empty = apply_code_mods_impl(&rom, "{}").unwrap_err();
        assert!(
            err_empty.contains("specifies no code_mods"),
            "unexpected error: {err_empty}"
        );
    }

    #[test]
    fn wasm_split_ppu_layers_encodes_all_four_pngs() {
        let mut ram = vec![0u8; ws_gfx::COLOR_RAM_SIZE];
        let mut ports = vec![0u8; ws_gfx::PORTS_SIZE];
        // WSC 4bpp planar mode, BG1 + BG2 + OAM enabled.
        ports[0] = 0x07;
        ports[4] = 0x08; // OAM table at 0x1000
        ports[6] = 1; // 1 sprite
        ports[7] = 0x10; // BG1 map at 0x0000, BG2 map at 0x0800
        ports[0x60] = 0xC0; // Color 4bpp planar
                            // Palette 0 color 1 = red, palette 1 color 1 = green, palette 8 color 1 = blue
        ram[0xfe02..0xfe04].copy_from_slice(&0x0f00u16.to_le_bytes());
        ram[0xfe22..0xfe24].copy_from_slice(&0x00f0u16.to_le_bytes());
        ram[0xff02..0xff04].copy_from_slice(&0x000fu16.to_le_bytes());
        // Tile 1 at 0x4020 (4bpp planar, 32 bytes): plane 0 set to 0xff -> index 1 everywhere.
        for row in 0..8 {
            ram[0x4020 + row * 4] = 0xff;
        }
        // BG1 (0,0) = tile 1, palette 0
        ram[0..2].copy_from_slice(&0x0001u16.to_le_bytes());
        // BG2 (1,0) = tile 1, palette 1
        ram[0x0802..0x0804].copy_from_slice(&0x0201u16.to_le_bytes());
        // Sprite 0 at (16, 0) using tile 1, palette 8, high priority
        let oam_off = 0x1000;
        ram[oam_off..oam_off + 4].copy_from_slice(&[0x01, 0x20, 0x00, 0x10]);

        let out = split_ppu_layers_impl(&ram, &ports).unwrap();
        assert_eq!((out.width, out.height), (224, 144));
        assert_eq!(out.mode, "color-4bpp-planar");
        assert!(out.bg1_enabled && out.bg2_enabled && out.oam_enabled);
        assert_eq!(out.sprite_count, 1);
        for png in [&out.composite, &out.bg1, &out.bg2, &out.oam] {
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            let decoded = formatkit_image::decode_png_rgba(png, 224 * 144).unwrap();
            assert_eq!((decoded.width, decoded.height), (224, 144));
        }
        // Rejects truncated RAM or ports.
        assert!(split_ppu_layers_impl(&ram[..0x100], &ports).is_err());
        assert!(split_ppu_layers_impl(&ram, &ports[..128]).is_err());
    }
}
