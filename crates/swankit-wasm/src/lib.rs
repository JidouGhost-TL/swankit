//! WebAssembly bindings for Swankit WonderSwan ROM, asset-map, save-data,
//! and IPS patch operations. All processing runs locally on caller-supplied
//! byte buffers with zero network or filesystem access.
#![forbid(unsafe_code)]

use formatkit_core::{Error, Image};
use formatkit_pixel::grayscale_palette;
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
    decode_asset, extract_audio_wav, is_audio_codec, palette_colors, render_font_with_options,
    render_palette_swatch, render_sprites, render_tilemap, render_tiles_with_options, replace,
    sha256_hex, Charmaps, LoadedAssetMap, ReplaceInput, Replacement,
};
use ws_gfx::{decode_tile, Arrangement, Order, TileFormat};
use ws_patch::{ApplyOptions, Patch};
use ws_rom::{publisher_name, Orientation, RomFacts};
use ws_saves::{DecodeContext, Format as SaveFormat};
use ws_sound::preview::{discover_rom_sound, render_rom_track_wav};

const DEFAULT_PCM_SAMPLE_RATE: u32 = 12_000;
/// Maximum RGBA image buffer allowed in WASM preview/composite rendering (16 MiB).
const MAX_WASM_IMAGE_BYTES: usize = 16 * 1024 * 1024;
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
}

/// Internal replacement output converted to a JS object at the WASM boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceDiffOutput {
    pub patched_rom: Vec<u8>,
    pub ips_patch: Vec<u8>,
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
    let report = loaded
        .verify(charmaps, rom)
        .map_err(|e| e.to_string())?;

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

    if asset.kind == Kind::Pcm || is_audio_codec(asset.codec) {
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
            let img = render_palette_swatch(&set).map_err(|e| e.to_string())?;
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

/// Pure-Rust core implementation of [`apply_ips`].
pub fn apply_ips_impl(rom: &[u8], ips: &[u8]) -> Result<Vec<u8>, String> {
    let patch = Patch::parse(ips).map_err(|e| e.to_string())?;
    patch
        .apply(rom, ApplyOptions::default())
        .map_err(|e| e.to_string())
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
    matches.sort_by(|a, b| {
        b.1.usable_flags
            .cmp(&a.1.usable_flags)
            .then_with(|| b.1.checks_passed.cmp(&a.1.checks_passed))
            .then_with(|| a.1.checks_failed.cmp(&b.1.checks_failed))
    });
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
    let ctx = DecodeContext::default();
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
            let current_value = if field
                .offset
                .checked_add(field.size)
                .is_some_and(|end| end <= save.len())
            {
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

    let out = json!({
        "id": fmt.id,
        "title": format_save_title(&fmt.id),
        "size": save.len(),
        "valid": evidence.is_some(),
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
                let field_index = if let Some(idx) = obj.get("field").and_then(Value::as_u64) {
                    usize::try_from(idx).map_err(|_| "field index overflow".to_owned())?
                } else if let Some(idx) = obj.get("index").and_then(Value::as_u64) {
                    usize::try_from(idx).map_err(|_| "field index overflow".to_owned())?
                } else if let Some(name) = obj
                    .get("name")
                    .or_else(|| obj.get("field"))
                    .and_then(Value::as_str)
                {
                    resolve_field_index(fmt, name)?
                } else {
                    return Err("edit entry must specify \"field\", \"index\", or \"name\"".into());
                };
                if field_index >= fmt.fields.len() {
                    return Err(format!("field index {field_index} out of range"));
                }
                let value = obj
                    .get("value")
                    .cloned()
                    .ok_or_else(|| "edit entry missing \"value\"".to_owned())?;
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
            for (key, value) in map {
                let field_index = resolve_field_index(fmt, &key)?;
                edits.push(ParsedEdit {
                    field_index,
                    value,
                    all_copies: None,
                });
            }
            Ok(edits)
        }
        _ => Err("edits_json must be a JSON array of edit objects or a field-to-value object".into()),
    }
}

/// Pure-Rust core implementation of [`edit_save`].
pub fn edit_save_impl(save: &[u8], title_id: &str, edits_json: &str) -> Result<Vec<u8>, String> {
    let fmt = ws_saves::format(title_id).map_err(|e| e.to_string())?;
    if !fmt.accepts_size(save.len()) {
        return Err(format!(
            "save size {} bytes is not declared by definition {}",
            save.len(),
            fmt.id
        ));
    }
    let edits = parse_save_edits(fmt, edits_json)?;
    let mut out = save.to_vec();

    for edit in edits {
        let targets: Vec<usize> = match edit.all_copies {
            Some(false) => vec![edit.field_index],
            Some(true) => fmt
                .copy_group_for_field(edit.field_index)
                .map(|g| g.fields.clone())
                .unwrap_or_else(|| vec![edit.field_index]),
            None => fmt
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

    let ctx = DecodeContext::default();
    fmt.fix_with_context(&mut out, "save.bin", &ctx)
        .map_err(|e| e.to_string())?;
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

/// Apply an IPS patch to a ROM image and return the patched bytes.
#[wasm_bindgen]
pub fn apply_ips(rom: &[u8], ips: &[u8]) -> Result<Vec<u8>, JsValue> {
    apply_ips_impl(rom, ips).map_err(|e| JsValue::from_str(&e))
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

// ---------------------------------------------------------------------------
// Sound discovery & synthesis (ws-sound)
// ---------------------------------------------------------------------------

/// Pure-Rust core implementation of [`discover_sound_tracks`].
pub fn discover_sound_tracks_impl(rom: &[u8]) -> Result<String, String> {
    let report = discover_rom_sound(rom).map_err(|e| e.to_string())?;
    serde_json::to_string(&report).map_err(|e| e.to_string())
}

/// Pure-Rust core implementation of [`render_sound_track_wav`].
pub fn render_sound_track_wav_impl(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>, String> {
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

// ---------------------------------------------------------------------------
// Enhanced PNG asset preview & composite tilemap rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelFormat {
    Bpp1,
    Bpp2Planar,
    Bpp4Planar,
    Bpp4Packed,
}

impl PixelFormat {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "ws.tiles.2bpp-planar" | "2bpp-planar" | "2bpp" => Ok(Self::Bpp2Planar),
            "ws.tiles.4bpp-planar" | "4bpp-planar" => Ok(Self::Bpp4Planar),
            "ws.tiles.4bpp-packed" | "4bpp-packed" => Ok(Self::Bpp4Packed),
            "ws.tiles.1bpp" | "1bpp" => Ok(Self::Bpp1),
            other => Err(format!(
                "unsupported pixel_format {other:?}; expected 1bpp, 2bpp-planar, 4bpp-planar, or 4bpp-packed"
            )),
        }
    }

    fn from_asset(asset: &Asset) -> Result<Self, String> {
        match (
            asset.format.bpp.unwrap_or(2),
            asset.format.layout.as_deref().unwrap_or("planar"),
        ) {
            (1, _) => Ok(Self::Bpp1),
            (2, "planar") => Ok(Self::Bpp2Planar),
            (4, "planar") => Ok(Self::Bpp4Planar),
            (4, "packed") => Ok(Self::Bpp4Packed),
            (bpp, layout) => Err(format!(
                "{}: unsupported tile format {bpp}bpp {layout}",
                asset.id
            )),
        }
    }

    const fn bytes_per_tile(self) -> usize {
        match self {
            Self::Bpp1 => 8,
            Self::Bpp2Planar => 16,
            Self::Bpp4Planar | Self::Bpp4Packed => 32,
        }
    }

    const fn colors(self) -> usize {
        match self {
            Self::Bpp1 => 2,
            Self::Bpp2Planar => 4,
            Self::Bpp4Planar | Self::Bpp4Packed => 16,
        }
    }

    fn decode_tiles(self, data: &[u8]) -> Result<Vec<[u8; 64]>, String> {
        let bpt = self.bytes_per_tile();
        let count = data.len() / bpt;
        if count == 0 {
            return Err(format!(
                "decoded tile data ({} bytes) is shorter than one {bpt}-byte tile",
                data.len()
            ));
        }
        let mut tiles = Vec::with_capacity(count);
        for i in 0..count {
            let off = i * bpt;
            let tile = match self {
                Self::Bpp1 => {
                    let mut px = [0u8; 64];
                    for row in 0..8 {
                        let byte = data[off + row];
                        for col in 0..8 {
                            px[row * 8 + col] = (byte >> (7 - col)) & 1;
                        }
                    }
                    px
                }
                Self::Bpp2Planar => {
                    decode_tile(data, off, TileFormat::Bpp2).map_err(|e| e.to_string())?
                }
                Self::Bpp4Planar => {
                    decode_tile(data, off, TileFormat::Bpp4Planar).map_err(|e| e.to_string())?
                }
                Self::Bpp4Packed => {
                    decode_tile(data, off, TileFormat::Bpp4Packed).map_err(|e| e.to_string())?
                }
            };
            tiles.push(tile);
        }
        Ok(tiles)
    }
}

fn parse_tile_order(raw: Option<&str>) -> Result<Arrangement, String> {
    match raw.map(str::trim) {
        None | Some("") | Some("linear") => Ok(Arrangement::PLAIN),
        Some("1x2") => Ok(Arrangement::TALL),
        Some("2x2") => Ok(Arrangement::GLYPH_ROW),
        Some("2x2-col") => Ok(Arrangement::GLYPH_COLUMN),
        Some(other) => Err(format!(
            "unsupported tile_order {other:?}; expected linear, 1x2, 2x2, or 2x2-col"
        )),
    }
}

fn grayscale_rgba(colors: usize) -> [[u8; 4]; 16] {
    let mut out = [[0, 0, 0, 255]; 16];
    for (dst, color) in out
        .iter_mut()
        .zip(grayscale_palette(colors).into_iter().rev())
    {
        *dst = color;
    }
    out
}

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
    formatkit_codec::encode_rgba_png(image, max_png_bytes).map_err(|e| e.to_string())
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

fn render_tiles_arranged(
    tiles: &[[u8; 64]],
    palette: &[[u8; 4]; 16],
    arrangement: Arrangement,
    columns: u32,
    transparent_zero: bool,
) -> Result<Image, String> {
    let tw = arrangement.tiles_wide as usize;
    let th = arrangement.tiles_high as usize;
    let group = tw * th;
    let cell_count = tiles.len().div_ceil(group);
    let cols = (columns.clamp(1, MAX_TILES_DIM) as usize).min(cell_count.max(1));
    let rows = cell_count.div_ceil(cols);
    let width = u32::try_from(
        cols.checked_mul(tw)
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| "tile sheet width overflow".to_owned())?,
    )
    .map_err(|_| "tile sheet width overflow".to_owned())?;
    let height = u32::try_from(
        rows.checked_mul(th)
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| "tile sheet height overflow".to_owned())?,
    )
    .map_err(|_| "tile sheet height overflow".to_owned())?;

    let mut rgba = Image::try_rgba_buffer(width, height, MAX_WASM_IMAGE_BYTES, "tile sheet")
        .map_err(|e| e.to_string())?;
    let total_bytes = Image::rgba_len(width, height).map_err(|e| e.to_string())?;
    rgba.resize(total_bytes, 0);

    let stride = width as usize;
    for cell_idx in 0..cell_count {
        let cell_x = (cell_idx % cols) * tw * 8;
        let cell_y = (cell_idx / cols) * th * 8;
        for sub in 0..group {
            let Some(tile) = tiles.get(cell_idx * group + sub) else {
                break;
            };
            let (tx, ty) = match arrangement.order {
                Order::RowMajor => (sub % tw, sub / tw),
                Order::ColumnMajor => (sub / th, sub % th),
            };
            let bx = cell_x + tx * 8;
            let by = cell_y + ty * 8;
            for py in 0..8 {
                for px in 0..8 {
                    let ci = usize::from(tile[py * 8 + px]);
                    let color = if transparent_zero && ci == 0 {
                        [0, 0, 0, 0]
                    } else {
                        palette[ci & 0x0f]
                    };
                    let at = ((by + py) * stride + (bx + px)) * 4;
                    rgba[at..at + 4].copy_from_slice(&color);
                }
            }
        }
    }
    Image::try_new(width, height, rgba).map_err(|e| e.to_string())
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
    let explicit_tile_opts = opts.pixel_format.is_some()
        || opts.tile_order.is_some()
        || opts.transparent_zero.is_some()
        || opts.tiles_per_row.is_some()
        || opts.palette_id.is_some()
        || opts.palette_index.is_some();

    let kind = asset_opt.map(|a| a.kind);
    let treat_as_tiles = matches!(kind, Some(Kind::Tiles | Kind::Font))
        || (opts.pixel_format.is_some() && !matches!(kind, Some(Kind::Palette)));

    let image = if treat_as_tiles {
        let format = if let Some(ref raw) = opts.pixel_format {
            PixelFormat::parse(raw)?
        } else if let Some(asset) = asset_opt {
            PixelFormat::from_asset(asset)?
        } else {
            PixelFormat::Bpp2Planar
        };
        let arrangement = parse_tile_order(opts.tile_order.as_deref())?;
        let tiles = format.decode_tiles(&decoded)?;

        let pal_name = opts
            .palette_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| asset_opt.and_then(|a| a.relations.palette.as_deref()));
        let palette = if let Some(name) = pal_name {
            let set = palette_colors(&bundle.asset_map, &bundle.charmaps, rom, &[name])
                .map_err(|e| e.to_string())?;
            let idx = if let Some(i) = opts.palette_index {
                usize::from(i.min(15))
            } else if let Some(asset) = asset_opt {
                asset
                    .format
                    .palette_index
                    .unwrap_or_default()
                    .usize()
                    .unwrap_or(0)
                    .min(15)
            } else {
                0
            };
            set.get(idx)
                .copied()
                .flatten()
                .or_else(|| set.iter().copied().flatten().next())
                .unwrap_or_else(|| grayscale_rgba(format.colors()))
        } else {
            grayscale_rgba(format.colors())
        };

        let default_cols = asset_opt
            .and_then(|a| a.format.width)
            .and_then(|w| w.usize().ok())
            .and_then(|w| u32::try_from(w).ok())
            .filter(|&w| w > 0)
            .unwrap_or(16);
        let columns = opts.tiles_per_row.unwrap_or(default_cols).clamp(1, MAX_TILES_DIM);
        let transparent_zero = opts.transparent_zero.unwrap_or(false);
        render_tiles_arranged(&tiles, &palette, arrangement, columns, transparent_zero)?
    } else if let Some(asset) = asset_opt {
        match asset.kind {
            Kind::Palette => {
                let set = palette_colors(&bundle.asset_map, &bundle.charmaps, rom, &[asset_id])
                    .map_err(|e| e.to_string())?;
                render_palette_swatch(&set).map_err(|e| e.to_string())?
            }
            Kind::Tilemap if !asset.relations.tiles.is_empty() && !explicit_tile_opts => {
                render_tilemap(&bundle.asset_map, &bundle.charmaps, rom, asset_id)
                    .map_err(|e| e.to_string())?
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
        Some(raw) => {
            serde_json::from_str(raw).map_err(|e| format!("invalid options_json: {e}"))?
        }
    };
    let bundle = load_map_and_charmaps(map_json)?;
    check_identity_cached(&bundle.asset_map, rom)?;

    let (tm_asset, tm_bytes) = decode_entry_bytes(&bundle, rom, tilemap_id)?;
    let (ts_asset, ts_bytes) = decode_entry_bytes(&bundle, rom, tileset_id)?;

    if tm_bytes.len() < 2 {
        return Err(format!(
            "{tilemap_id}: tilemap data ({} bytes) has no 16-bit entries",
            tm_bytes.len()
        ));
    }
    let word_count = tm_bytes.len() / 2;

    let format = if let Some(ref raw) = opts.pixel_format {
        PixelFormat::parse(raw)?
    } else if let Some(asset) = ts_asset {
        PixelFormat::from_asset(asset)?
    } else {
        PixelFormat::Bpp2Planar
    };
    let tiles = format.decode_tiles(&ts_bytes)?;

    let default_w = tm_asset
        .and_then(|a| a.format.width)
        .and_then(|w| w.usize().ok())
        .and_then(|w| u32::try_from(w).ok())
        .filter(|&w| w > 0)
        .unwrap_or(32);
    let width_tiles = opts.width_tiles.unwrap_or(default_w).clamp(1, MAX_TILES_DIM);

    let default_h = tm_asset
        .and_then(|a| a.format.height)
        .and_then(|h| h.usize().ok())
        .and_then(|h| u32::try_from(h).ok())
        .filter(|&h| h > 0)
        .unwrap_or_else(|| (word_count.div_ceil(width_tiles as usize) as u32).max(1));
    let height_tiles = opts
        .height_tiles
        .unwrap_or(default_h)
        .clamp(1, MAX_TILES_DIM);

    // Resolve palettes (explicit palette_id -> tilemap relations -> tileset relation -> grayscale).
    let mut palettes: [Option<[[u8; 4]; 16]>; 16] = [None; 16];
    let pal_names: Vec<&str> = if let Some(id) = palette_id.filter(|s| !s.is_empty()) {
        vec![id]
    } else if let Some(asset) = tm_asset.filter(|a| !a.relations.palettes.is_empty()) {
        asset.relations.palettes.iter().map(String::as_str).collect()
    } else if let Some(p) = tm_asset.and_then(|a| a.relations.palette.as_deref()) {
        vec![p]
    } else if let Some(p) = ts_asset.and_then(|a| a.relations.palette.as_deref()) {
        vec![p]
    } else {
        Vec::new()
    };

    if !pal_names.is_empty() {
        let loaded_pals = palette_colors(&bundle.asset_map, &bundle.charmaps, rom, &pal_names)
            .map_err(|e| e.to_string())?;
        for (dst, src) in palettes.iter_mut().zip(loaded_pals.into_iter()) {
            *dst = src;
        }
    }
    let fallback_pal = palettes
        .iter()
        .copied()
        .flatten()
        .next()
        .unwrap_or_else(|| grayscale_rgba(format.colors()));

    let px_w = width_tiles * 8;
    let px_h = height_tiles * 8;
    let max_composite_bytes = (MAX_TILES_DIM as usize * 8) * (MAX_TILES_DIM as usize * 8) * 4;
    let mut rgba = Image::try_rgba_buffer(px_w, px_h, max_composite_bytes, "tilemap composite")
        .map_err(|e| e.to_string())?;
    let total_bytes = Image::rgba_len(px_w, px_h).map_err(|e| e.to_string())?;
    rgba.resize(total_bytes, 0);

    let tile_base = opts.tile_base.unwrap_or(0) as usize;
    let pal_offset = opts.palette_offset.unwrap_or(0) & 0x0f;
    let transparent_zero = opts.transparent_zero.unwrap_or(false);
    let stride = px_w as usize;
    let total_cells = (width_tiles as usize) * (height_tiles as usize);

    for cell in 0..total_cells.min(word_count) {
        let word = u16::from_le_bytes([tm_bytes[cell * 2], tm_bytes[cell * 2 + 1]]);
        let base_tile = usize::from(word & 0x01ff);
        let pal_idx = ((((word >> 9) & 0x0f) as u8).wrapping_add(pal_offset)) & 0x0f;
        let bank = (word & 0x2000) != 0;
        let h_flip = (word & 0x4000) != 0;
        let v_flip = (word & 0x8000) != 0;

        let raw_idx = base_tile + if bank && tiles.len() > 512 { 512 } else { 0 };
        let tile_idx = raw_idx.saturating_sub(tile_base).min(tiles.len() - 1);
        let tile = &tiles[tile_idx];
        let pal = palettes[usize::from(pal_idx)].unwrap_or(fallback_pal);

        let bx = (cell % width_tiles as usize) * 8;
        let by = (cell / width_tiles as usize) * 8;
        for py in 0..8 {
            let sy = if v_flip { 7 - py } else { py };
            for px in 0..8 {
                let sx = if h_flip { 7 - px } else { px };
                let ci = usize::from(tile[sy * 8 + sx]);
                let color = if transparent_zero && ci == 0 {
                    [0, 0, 0, 0]
                } else {
                    pal[ci & 0x0f]
                };
                let at = ((by + py) * stride + (bx + px)) * 4;
                rgba[at..at + 4].copy_from_slice(&color);
            }
        }
    }

    let image = Image::try_new(px_w, px_h, rgba).map_err(|e| e.to_string())?;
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
        let tiles = preview_asset_impl(&rom, &map, "tiles.sample", Some(&custom_pal), Some(1), None)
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

        let rle_wav =
            preview_asset_impl(&rom, &fk_map, "pcm.rle", None, None, Some(11_025)).expect("rle");
        match rle_wav {
            PreviewOutput::Wav { sample_rate, wav } => {
                assert_eq!(sample_rate, 11_025);
                assert_eq!(&wav[0..4], b"RIFF");
            }
            other => panic!("expected wav for rle-pcm-00, got {other:?}"),
        }

        let s8_wav =
            preview_asset_impl(&rom, &fk_map, "pcm.signed", None, None, None).expect("s8");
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
    fn list_save_defs_contains_all_bundled_definitions() {
        let defs: Value =
            serde_json::from_str(&list_save_defs_impl().expect("list_save_defs")).expect("json");
        let arr = defs.as_array().expect("array");
        assert_eq!(arr.len(), 142);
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
        // Pick the first bundled definition that has both a scalar field and a copy group
        let formats = ws_saves::formats().expect("formats");
        let fmt = formats
            .iter()
            .find(|f| {
                !f.copy_groups().is_empty()
                    && f.definition()["media"][0]["sizes"][0]
                        .as_u64()
                        .is_some()
            })
            .expect("bundled format with copy_groups");
        let size = fmt.definition()["media"][0]["sizes"][0].as_u64().unwrap() as usize;

        // Build a synthetic image of the declared size and repair it via fix()
        let mut save = vec![0u8; size];
        let ctx = DecodeContext::default();
        // Ensure fix works or test inspect + edit on a format whose fix() succeeds on zeroed buffer
        let (target_fmt, base_save, group_field_idx, new_val) = formats
            .iter()
            .filter(|f| !f.copy_groups().is_empty())
            .find_map(|f| {
                let sz = f.definition()["media"][0]["sizes"][0].as_u64()? as usize;
                let mut buf = vec![0u8; sz];
                let group = f.copy_groups().first()?;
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
                if f.fix_with_context(&mut buf, "save.bin", &ctx).is_err() {
                    return None;
                }
                Some((f, buf, field_idx, val))
            })
            .unwrap_or_else(|| {
                let _ = fmt.fix_with_context(&mut save, "save.bin", &ctx);
                let field_idx = fmt.copy_groups()[0].fields[0];
                (fmt, save, field_idx, json!(1))
            });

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
        let patched =
            edit_save_impl(&base_save, &target_fmt.id, &edits).expect("edit save");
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
        put(&mut rom, &mut p, &[0x03, 0xf0, 0x2e, 0x8a, 0x04, 0xe6, 0x8c]);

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
        assert_ne!(png_2x2, png_2x2_col, "2x2 and 2x2-col must arrange tiles differently");

        // Verify transparent_zero sets alpha=0 on pixel (0,0) vs opaque when false
        let dec_trans = formatkit_codec::decode_png_rgba(&png_2x2, 1024 * 1024)
            .expect("decode trans png");
        assert_eq!(dec_trans.rgba[3], 0, "index 0 should have alpha=0");
        assert_eq!(dec_trans.rgba[7], 255, "index 1 should have alpha=255");

        // 1bpp, 2bpp-planar, 4bpp-planar format overrides all produce valid PNGs
        for fmt in ["1bpp", "ws.tiles.1bpp", "2bpp-planar", "4bpp-planar"] {
            let opts = json!({ "pixel_format": fmt, "tiles_per_row": 8 }).to_string();
            let png = preview_asset_with_options_impl(&rom, &map, "tiles.quad", &opts)
                .expect(fmt);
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
        let words: [u16; 4] = [
            0x0000,
            0x4000 | (1 << 9),
            0x8000,
            500 | (1 << 9),
        ];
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
        let img = formatkit_codec::decode_png_rgba(&png, 1024 * 1024).expect("decode");
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            [img.rgba[at], img.rgba[at + 1], img.rgba[at + 2], img.rgba[at + 3]]
        };
        assert_eq!(px(0, 0), [255, 0, 0, 255], "(0,0) normal pal 0 red");
        assert_eq!(px(15, 0), [0, 255, 0, 255], "(15,0) hflip pal 1 green");
        assert_eq!(px(0, 15), [255, 0, 0, 255], "(0,15) vflip pal 0 red");
        assert_eq!(px(15, 15), [0, 0, 255, 255], "(15,15) OOB clamped to tile 1 pal 1 blue");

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
}
