//! Extraction: every mapped asset to a file, plus an index.
use crate::data::decode_asset;
use crate::gfx::{
    is_vertical_rom, palette_colors, parse_palette_override, render_palette_swatch_for,
    render_screen, render_sprites, render_tilemap, render_tiles, rotate_ccw_90, MAX_IMAGE_BYTES,
};
use crate::map::{Asset, AssetMap, Codec, Kind};
use crate::refs::{read_reference, references_for};
use crate::text::Charmaps;
use crate::{check_identity, malformed, sha256_hex};
use formatkit_core::{Image, Result};
use serde_json::{json, Value};
use ws_text::{FontDefinition, FontFormat, GlyphOrder};

/// File content: images are encoded by the caller (PNG at the CLI edge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractedFile {
    Image(Image),
    Bytes(Vec<u8>),
}

/// Options for [`extract_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ExtractOptions {
    /// When `true` and the ROM header declares vertical orientation, rotate
    /// rendered tile, font, sprite, tilemap, and screen images 90 degrees CCW
    /// so they appear upright. No-op on horizontal ROMs; palette swatches are
    /// never rotated.
    pub upright: bool,
}

#[derive(Debug)]
pub struct Extraction {
    /// Relative file names and contents.
    pub files: Vec<(String, ExtractedFile)>,
    /// `index.json` content.
    pub index: Value,
    /// Assets or screens that failed; their errors are also in the index.
    pub failures: usize,
}

pub(crate) fn font_definition(asset: &Asset) -> Result<FontDefinition> {
    let f = &asset.format;
    let format = match (f.bpp.unwrap_or(1), f.layout.as_deref().unwrap_or("planar")) {
        (1, _) => FontFormat::Bpp1,
        (2, _) => FontFormat::Bpp2,
        (4, "planar") => FontFormat::Bpp4Planar,
        (4, "packed") => FontFormat::Bpp4Packed,
        _ => return Err(malformed(format!("{}: font bpp", asset.id))),
    };
    let order = match f.order.as_deref().unwrap_or("row") {
        "row" => GlyphOrder::Row,
        "column" => GlyphOrder::Column,
        other => return Err(malformed(format!("{}: glyph order {other:?}", asset.id))),
    };
    let tiles_wide = f.tiles_wide.unwrap_or(1);
    let tiles_high = f.tiles_high.unwrap_or(1);
    if tiles_wide == 0 || tiles_high == 0 {
        return Err(malformed(format!(
            "{}: font tiles_wide and tiles_high must be >= 1",
            asset.id
        )));
    }
    let tile_bytes: usize = match format {
        FontFormat::Bpp1 => 8,
        FontFormat::Bpp2 => 16,
        _ => 32,
    };
    let tw = usize::try_from(tiles_wide)
        .map_err(|_| malformed(format!("{}: font tiles_wide overflow", asset.id)))?;
    let th = usize::try_from(tiles_high)
        .map_err(|_| malformed(format!("{}: font tiles_high overflow", asset.id)))?;
    let natural = tw
        .checked_mul(th)
        .and_then(|n| n.checked_mul(tile_bytes))
        .ok_or_else(|| malformed(format!("{}: font stride overflow", asset.id)))?;
    Ok(FontDefinition {
        offset: 0,
        count: f
            .count
            .ok_or_else(|| malformed(format!("{}: font count", asset.id)))?
            .usize()?,
        stride: f.stride.map_or(Ok(natural), |s| s.usize())?,
        format,
        tiles_wide,
        tiles_high,
        order,
        tile_offsets: f
            .tile_offsets
            .iter()
            .flatten()
            .map(|n| n.usize())
            .collect::<Result<_>>()?,
        widths: vec![],
        width_table: None,
    })
}

pub(crate) fn font_palette(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
) -> Result<Vec<[u8; 4]>> {
    let def = font_definition(asset)?;
    let colors = match def.format {
        FontFormat::Bpp1 => 2,
        FontFormat::Bpp2 => 4,
        _ => 16,
    };
    Ok(crate::gfx::preview_palette(map, charmaps, rom, asset, colors)?.to_vec())
}

/// Render decoded font bytes as a glyph sheet with optional palette override
/// and column-count override.
pub fn render_font_with_options(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    decoded: &[u8],
    palette_override: Option<&[u8]>,
    tiles_per_row: Option<u32>,
) -> Result<Image> {
    let def = font_definition(asset)?;
    let palette = if let Some(ov) = palette_override.filter(|b| !b.is_empty()) {
        parse_palette_override(ov)?.to_vec()
    } else {
        font_palette(map, charmaps, rom, asset)?
    };
    let columns = match tiles_per_row {
        Some(n) if n > 0 => n as usize,
        _ => asset.format.width.map_or(Ok(16), |w| w.usize())?.max(1),
    };
    let gw = usize::try_from(def.tiles_wide)
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(|| malformed(format!("{}: font glyph width overflow", asset.id)))?;
    let gh = usize::try_from(def.tiles_high)
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(|| malformed(format!("{}: font glyph height overflow", asset.id)))?;
    let rows = def.count.div_ceil(columns);
    let w = columns
        .checked_mul(gw)
        .ok_or_else(|| malformed(format!("{}: font sheet width overflow", asset.id)))?;
    let h = rows
        .checked_mul(gh)
        .ok_or_else(|| malformed(format!("{}: font sheet height overflow", asset.id)))?;
    let w_u32 = u32::try_from(w)
        .map_err(|_| malformed(format!("{}: font sheet width overflow", asset.id)))?;
    let h_u32 = u32::try_from(h)
        .map_err(|_| malformed(format!("{}: font sheet height overflow", asset.id)))?;
    let gw_u32 = u32::try_from(gw)
        .map_err(|_| malformed(format!("{}: font glyph width overflow", asset.id)))?;
    let gh_u32 = u32::try_from(gh)
        .map_err(|_| malformed(format!("{}: font glyph height overflow", asset.id)))?;
    let mut rgba = Image::try_rgba_buffer(w_u32, h_u32, MAX_IMAGE_BYTES, "font sheet")?;
    rgba.resize(Image::rgba_len(w_u32, h_u32)?, 0);
    let mut dst = formatkit_pixel::RgbaViewMut::new(&mut rgba, w_u32, h_u32)
        .map_err(|e| malformed(e.to_string()))?;
    for g in 0..def.count {
        let glyph = def.glyph(decoded, g, &palette, MAX_IMAGE_BYTES)?.image;
        let ox = u32::try_from((g % columns) * gw)
            .map_err(|_| malformed(format!("{}: font blit x overflow", asset.id)))?;
        let oy = u32::try_from((g / columns) * gh)
            .map_err(|_| malformed(format!("{}: font blit y overflow", asset.id)))?;
        let src = formatkit_pixel::RgbaView::new(&glyph.rgba, gw_u32, gh_u32)
            .map_err(|e| malformed(e.to_string()))?;
        formatkit_pixel::blit_rgba(
            &mut dst,
            ox,
            oy,
            src,
            formatkit_pixel::BlitOptions::default(),
        )
        .map_err(|e| malformed(e.to_string()))?;
    }
    Image::try_new(w_u32, h_u32, rgba)
}

/// Render a font asset as a glyph sheet (`format.width` columns, default 16).
pub fn render_font(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Image> {
    let asset = map.asset(id)?;
    let data = decode_asset(map, charmaps, rom, id)?.decoded;
    render_font_with_options(map, charmaps, rom, asset, &data, None, None)
}

pub(crate) fn font_sheet(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
) -> Result<Image> {
    let data = decode_asset(map, charmaps, rom, &asset.id)?.decoded;
    render_font_with_options(map, charmaps, rom, asset, &data, None, None)
}

/// Whether `codec` produces PCM audio samples directly.
pub fn is_audio_codec(codec: Codec) -> bool {
    matches!(
        codec,
        Codec::RlePcm00
            | Codec::Dpcm6bit
            | Codec::Dpcm4bitNibble
            | Codec::Dpcm4bitSm
            | Codec::Wave4bitPacked
    )
}

/// Infer a codec's playback sample rate from the raw ROM bytes at `offset`.
pub fn codec_audio_sample_rate(codec: Codec, rom: &[u8], offset: usize) -> Option<u32> {
    let tail = rom.get(offset..)?;
    match codec {
        Codec::Dpcm4bitNibble => Some(ws_compress::dpcm_4bit_nibble::DEFAULT_SAMPLE_RATE),
        Codec::Dpcm4bitSm => ws_compress::dpcm_4bit_sm::header_sample_rate(tail),
        Codec::Wave4bitPacked => ws_compress::wave_4bit_packed::header_sample_rate(tail),
        _ => None,
    }
}

/// Encode decoded PCM bytes for `asset` as a WAV file using resolved sample rate
/// (`override_rate` -> `asset.format.sample_rate` -> `codec_audio_sample_rate` -> `default_rate`).
///
/// Returns `(resolved_sample_rate, wav_bytes)`.
pub fn extract_audio_wav(
    asset: &Asset,
    rom: &[u8],
    stored_offset: usize,
    decoded: &[u8],
    override_rate: Option<u32>,
    default_rate: Option<u32>,
) -> Result<(u32, Vec<u8>)> {
    let header_rate = codec_audio_sample_rate(asset.codec, rom, stored_offset);
    let rate = override_rate
        .filter(|&r| r > 0)
        .or(asset.format.sample_rate)
        .or(header_rate)
        .or(default_rate)
        .ok_or_else(|| malformed(format!("{}: pcm sample_rate", asset.id)))?;
    let pcm = match asset.format.sample_format.as_deref().unwrap_or("u8") {
        "pcm-u4-packed" if asset.is_packed_pcm_effect() => {
            if decoded.len() > ws_sound::render::MAX_FRAMES / 2 {
                return Err(malformed(format!(
                    "{}: packed PCM exceeds sample limit",
                    asset.id
                )));
            }
            let samples: Vec<u8> = decoded.iter().flat_map(|&b| [b << 4, b & 0xf0]).collect();
            ws_sound::render::unsigned_pcm(&samples, rate, samples.len())?
        }
        "u8" => ws_sound::render::unsigned_pcm(decoded, rate, decoded.len())?,
        "s8" => ws_sound::render::signed_pcm(decoded, rate, decoded.len())?,
        other => {
            return Err(malformed(format!(
                "{}: unsupported pcm sample_format {other:?}",
                asset.id
            )))
        }
    };
    Ok((rate, formatkit_audio::encode_wav_pcm(&pcm)?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lightweight validation path for `verify()` that reuses an already-decoded `Stored`
/// payload and skips unused SHA-256, JSON/TSV serialization, and output buffer cloning.
pub(crate) fn verify_asset_render(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    stored: &crate::data::Stored,
) -> Result<()> {
    let id = &asset.id;
    match asset.kind {
        Kind::Tiles => {
            render_tiles(map, charmaps, rom, id)?;
        }
        Kind::Tilemap if asset.relations.tiles.is_empty() => {}
        Kind::Tilemap => {
            render_tilemap(map, charmaps, rom, id)?;
        }
        Kind::SpriteTable if asset.relations.tiles.is_empty() => {}
        Kind::SpriteTable => {
            render_sprites(map, charmaps, rom, id)?;
        }
        Kind::Palette => {
            let set = palette_colors(map, charmaps, rom, &[id])?;
            render_palette_swatch_for(asset, &set)?;
        }
        Kind::Font => {
            font_sheet(map, charmaps, rom, asset)?;
        }
        Kind::Text => {
            charmaps.decode(asset, &stored.decoded)?;
        }
        Kind::PointerTable => {
            if let Some(enc) = &asset.format.pointer {
                let stride = asset
                    .format
                    .stride
                    .map_or(Ok(usize::from(enc.width)), |s| s.usize())?;
                let inner = asset.format.pointer_offset.unwrap_or_default().usize()?;
                let count = asset
                    .format
                    .count
                    .map_or(Ok(stored.length / stride.max(1)), |c| c.usize())?;
                for i in 0..count {
                    let at = i
                        .checked_mul(stride)
                        .and_then(|o| stored.offset.checked_add(o))
                        .and_then(|o| o.checked_add(inner))
                        .ok_or_else(|| malformed(format!("{id}: pointer table offset overflow")))?;
                    let _ = read_reference(rom, at, enc)?;
                }
            }
        }
        kind if kind == Kind::Pcm || asset.is_packed_pcm_effect() => {
            let _ = extract_audio_wav(asset, rom, stored.offset, &stored.decoded, None, None)?;
        }
        Kind::DataTable if crate::schema_data::is_schema_data(asset) => {
            crate::schema_data::verify_schema_data_with_charmaps(
                asset,
                &stored.decoded,
                Some(charmaps),
            )?;
        }
        Kind::Pcm | Kind::Music | Kind::SoundEffect | Kind::DataTable | Kind::Other => {}
    }
    Ok(())
}

pub(crate) fn extract_one(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    files: &mut Vec<(String, ExtractedFile)>,
    rotate_upright: bool,
) -> Result<Value> {
    let stored = decode_asset(map, charmaps, rom, &asset.id)?;
    let stored_offset = stored.offset;
    let stored_length = stored.length;
    let decoded_length = stored.decoded.len();
    let decoded_sha256 = sha256_hex(&stored.decoded);
    let mut decoded_bytes = Some(stored.decoded);
    let emit_decoded_bin = asset.codec != Codec::Raw
        && matches!(
            asset.kind,
            Kind::Tiles | Kind::Tilemap | Kind::Palette | Kind::Font
        );
    let id = &asset.id;
    let mut names = Vec::new();
    let mut add = |name: String, file: ExtractedFile, files: &mut Vec<_>| {
        names.push(name.clone());
        files.push((name, file));
    };
    let maybe_rotate = |img: Image| -> Result<Image> {
        if rotate_upright {
            rotate_ccw_90(&img)
        } else {
            Ok(img)
        }
    };
    let mut extra = json!({});
    match asset.kind {
        Kind::Tiles => add(
            format!("{id}.png"),
            ExtractedFile::Image(maybe_rotate(render_tiles(map, charmaps, rom, id)?)?),
            files,
        ),
        Kind::Tilemap if asset.relations.tiles.is_empty() => {
            // No tile relation declared: the words are extracted, not rendered.
            extra = json!({"rendered": false, "reason": "no tiles relation"});
            let bytes = if emit_decoded_bin {
                decoded_bytes.as_ref().cloned().unwrap_or_default()
            } else {
                decoded_bytes.take().unwrap_or_default()
            };
            add(format!("{id}.bin"), ExtractedFile::Bytes(bytes), files);
        }
        Kind::Tilemap => add(
            format!("{id}.png"),
            ExtractedFile::Image(maybe_rotate(render_tilemap(map, charmaps, rom, id)?)?),
            files,
        ),
        Kind::SpriteTable if asset.relations.tiles.is_empty() => {
            extra = json!({"rendered": false, "reason": "no tiles relation"});
            add(
                format!("{id}.bin"),
                ExtractedFile::Bytes(decoded_bytes.take().unwrap_or_default()),
                files,
            );
        }
        Kind::SpriteTable => {
            add(
                format!("{id}.png"),
                ExtractedFile::Image(maybe_rotate(render_sprites(map, charmaps, rom, id)?)?),
                files,
            );
            add(
                format!("{id}.bin"),
                ExtractedFile::Bytes(decoded_bytes.take().unwrap_or_default()),
                files,
            );
        }
        Kind::Palette => {
            let set = palette_colors(map, charmaps, rom, &[id])?;
            add(
                format!("{id}.png"),
                ExtractedFile::Image(render_palette_swatch_for(asset, &set)?),
                files,
            );
        }
        Kind::Font => add(
            format!("{id}.png"),
            ExtractedFile::Image(maybe_rotate(font_sheet(map, charmaps, rom, asset)?)?),
            files,
        ),
        Kind::Text => {
            let decoded = charmaps.decode(asset, decoded_bytes.as_deref().unwrap_or(&[]))?;
            let mut codes = String::new();
            for t in &decoded.tokens {
                codes.push_str(&format!(
                    "{}\t{}\n",
                    hex(&t.bytes),
                    serde_json::to_string(&t.text).unwrap_or_default()
                ));
            }
            extra = json!({"text": decoded.text, "terminated": decoded.terminated, "consumed": decoded.consumed});
            add(
                format!("{id}.txt"),
                ExtractedFile::Bytes(format!("{}\n", decoded.text).into_bytes()),
                files,
            );
            add(
                format!("{id}.codes.tsv"),
                ExtractedFile::Bytes(codes.into_bytes()),
                files,
            );
        }
        Kind::PointerTable => {
            let mut entries = Vec::new();
            if let Some(enc) = &asset.format.pointer {
                let stride = asset
                    .format
                    .stride
                    .map_or(Ok(usize::from(enc.width)), |s| s.usize())?;
                let inner = asset.format.pointer_offset.unwrap_or_default().usize()?;
                let count = asset
                    .format
                    .count
                    .map_or(Ok(stored_length / stride.max(1)), |c| c.usize())?;
                for i in 0..count {
                    let at = i
                        .checked_mul(stride)
                        .and_then(|o| stored_offset.checked_add(o))
                        .and_then(|o| o.checked_add(inner))
                        .ok_or_else(|| malformed(format!("{id}: pointer table offset overflow")))?;
                    let value = read_reference(rom, at, enc)?;
                    let target = asset.relations.targets.get(i).cloned().flatten();
                    entries.push(json!({"index": i, "at": at, "value": format!("0x{value:x}"), "target": target}));
                }
            }
            add(
                format!("{id}.json"),
                ExtractedFile::Bytes(
                    serde_json::to_vec_pretty(&entries).map_err(|e| malformed(e.to_string()))?,
                ),
                files,
            );
            add(
                format!("{id}.bin"),
                ExtractedFile::Bytes(decoded_bytes.take().unwrap_or_default()),
                files,
            );
        }
        Kind::Pcm => {
            let (_rate, wav) = extract_audio_wav(
                asset,
                rom,
                stored_offset,
                decoded_bytes.as_deref().unwrap_or(&[]),
                None,
                None,
            )?;
            add(format!("{id}.wav"), ExtractedFile::Bytes(wav), files);
        }
        Kind::DataTable if crate::schema_data::is_schema_data(asset) => {
            let (schema_id, json_val, claimed_bytes) =
                crate::schema_data::decode_schema_json_with_charmaps(
                    asset,
                    decoded_bytes.as_deref().unwrap_or(&[]),
                    Some(charmaps),
                )?;
            extra = json!({"schema_id": schema_id, "claimed_bytes": claimed_bytes});
            let mut json_bytes =
                serde_json::to_vec_pretty(&json_val).map_err(|e| malformed(e.to_string()))?;
            json_bytes.push(b'\n');
            add(
                format!("{id}.json"),
                ExtractedFile::Bytes(json_bytes),
                files,
            );
            add(
                format!("{id}.bin"),
                ExtractedFile::Bytes(decoded_bytes.take().unwrap_or_default()),
                files,
            );
        }
        Kind::Music | Kind::SoundEffect | Kind::DataTable | Kind::Other => {
            if asset.is_packed_pcm_effect() {
                let (_, wav) = extract_audio_wav(
                    asset,
                    rom,
                    stored_offset,
                    decoded_bytes.as_deref().unwrap_or_default(),
                    None,
                    None,
                )?;
                add(format!("{id}.wav"), ExtractedFile::Bytes(wav), files);
            }
            add(
                format!("{id}.bin"),
                ExtractedFile::Bytes(decoded_bytes.take().unwrap_or_default()),
                files,
            );
        }
    }
    if emit_decoded_bin {
        if let Some(bytes) = decoded_bytes.take() {
            add(
                format!("{id}.decoded.bin"),
                ExtractedFile::Bytes(bytes),
                files,
            );
        }
    }
    let refs = references_for(map, id)?;
    Ok(json!({
        "id": id,
        "kind": asset.kind.name(),
        "offset": stored_offset,
        "stored_length": stored_length,
        "decoded_length": decoded_length,
        "decoded_sha256": decoded_sha256,
        "codec": asset.codec,
        "confidence": asset.confidence,
        "references": refs.len(),
        "files": names,
        "details": extra,
    }))
}

/// Extract every asset and screen. Per-asset failures are recorded, not hidden.
pub fn extract(map: &AssetMap, charmaps: &Charmaps, rom: &[u8]) -> Result<Extraction> {
    extract_with(map, charmaps, rom, &ExtractOptions::default())
}

/// Extract every asset and screen with options (e.g. `--upright` vertical rotation).
pub fn extract_with(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    options: &ExtractOptions,
) -> Result<Extraction> {
    check_identity(map, rom)?;
    let rotate_upright = options.upright && is_vertical_rom(rom);
    let mut files = Vec::new();
    let mut assets = Vec::new();
    let mut failures = 0;
    for asset in &map.assets {
        match extract_one(map, charmaps, rom, asset, &mut files, rotate_upright) {
            Ok(v) => assets.push(v),
            Err(e) => {
                failures += 1;
                assets.push(
                    json!({"id": asset.id, "kind": asset.kind.name(), "error": e.to_string()}),
                );
            }
        }
    }
    let mut screens = Vec::new();
    for screen in &map.screens {
        match render_screen(map, charmaps, rom, &screen.id).and_then(|img| {
            if rotate_upright {
                rotate_ccw_90(&img)
            } else {
                Ok(img)
            }
        }) {
            Ok(image) => {
                let name = format!("{}.png", screen.id);
                files.push((name.clone(), ExtractedFile::Image(image)));
                screens.push(json!({"id": screen.id, "file": name}));
            }
            Err(e) => {
                failures += 1;
                screens.push(json!({"id": screen.id, "error": e.to_string()}));
            }
        }
    }
    let index = json!({
        "schema": "swankit-asset-extract/1",
        "rom_sha256": map.rom.sha256,
        "rom_size": rom.len(),
        "upright_rotated": rotate_upright,
        "assets": assets,
        "screens": screens,
        "failures": failures,
    });
    Ok(Extraction {
        files,
        index,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_audio_sample_rate_handles_1byte_wave_at_eof_and_dpcm_nibble() {
        let rom = [0x00, 0x21]; // 1-byte Wave4bitPacked header (12 kHz) at the final byte
        assert_eq!(
            codec_audio_sample_rate(Codec::Wave4bitPacked, &rom, 1),
            Some(12_000)
        );
        assert_eq!(
            codec_audio_sample_rate(Codec::Dpcm4bitNibble, &rom, 0),
            Some(ws_compress::dpcm_4bit_nibble::DEFAULT_SAMPLE_RATE)
        );
        assert_eq!(
            codec_audio_sample_rate(Codec::Wave4bitPacked, &rom, 2),
            None
        );
    }
}
