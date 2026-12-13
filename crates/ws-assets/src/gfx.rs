//! Rendering and its inverse for located graphics. Tile, map-word and palette
//! grammars come from `ws-gfx` (WSdev Display/Tile_Data, Display/Palette,
//! Display/Screen); the tile encoder is `ws_gfx::encode_tile`.
use crate::data::decode_asset;
use crate::malformed;
use crate::map::{parse_rgb, Asset, AssetMap, Kind, Layer, SpriteLayer, Window};
use crate::text::Charmaps;
use formatkit_core::{Endian, Error, Image, Result};
use formatkit_pixel::{
    blit_indexed_tile_8x8, compose_grid_atlas, grayscale_palette, nearest_palette_index,
    render_palette_swatch_into as fk_render_palette_swatch_into, unpack_planar_tile_8x8_into,
    BitOrder, GridAtlasLayout, IndexedTileBlit, PackError, PaletteDistanceMetric,
    PaletteSwatchLayout, Pixel16Format, PlanarPlanes,
};
use std::collections::BTreeMap;
use ws_gfx::{
    decode_tile, encode_tile, transparent, Arrangement, ColorPalettes, MapEntry, Order, Sprite,
    TileFormat, HEIGHT, WIDTH,
};

/// Largest rendered image.
pub const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Hardware palettes.
const PALETTES: usize = 16;
/// Tile slots: a colour-mode map word addresses 1024; engine maps with
/// 12-bit indices address up to 4096 tiles of their own blob.
const TILE_SLOTS: usize = 4096;

pub type Rgba = [u8; 4];
pub type PaletteSet = Vec<Option<[Rgba; 16]>>;

pub(crate) fn tile_format(asset: &Asset) -> Result<TileFormat> {
    let f = &asset.format;
    match (f.bpp.unwrap_or(2), f.layout.as_deref().unwrap_or("planar")) {
        (2, "planar") => Ok(TileFormat::Bpp2),
        (4, "planar") => Ok(TileFormat::Bpp4Planar),
        (4, "packed") => Ok(TileFormat::Bpp4Packed),
        (bpp, layout) => Err(malformed(format!(
            "{}: unsupported tile format {bpp}bpp {layout}",
            asset.id
        ))),
    }
}

fn grayscale(colors: usize) -> [Rgba; 16] {
    let mut out = [[0, 0, 0, 255]; 16];
    for (dst, color) in out
        .iter_mut()
        .zip(grayscale_palette(colors).into_iter().rev())
    {
        *dst = color;
    }
    out
}

fn is_all_black(palette: &[Rgba; 16], colors: usize) -> bool {
    let n = colors.clamp(1, 16);
    palette[..n]
        .iter()
        .all(|c| c[0] == 0 && c[1] == 0 && c[2] == 0)
}

fn fallback_if_all_black(palette: [Rgba; 16], colors: usize) -> [Rgba; 16] {
    if is_all_black(&palette, colors) {
        grayscale(colors)
    } else {
        palette
    }
}

fn has_palette_target(map: &AssetMap, name: &str) -> bool {
    map.palettes.contains_key(name) || map.asset(name).is_ok()
}

/// Hardware palettes provided by palette assets and inline palettes.
pub fn palette_colors(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    names: &[&str],
) -> Result<PaletteSet> {
    let mut set: PaletteSet = vec![None; PALETTES];
    for name in names {
        if let Some(inline) = map.palettes.get(*name) {
            let colors = inline
                .colors
                .iter()
                .map(|c| parse_rgb(c))
                .collect::<Result<Vec<_>>>()?;
            for (i, chunk) in colors.chunks(16).enumerate() {
                let mut p = [[0, 0, 0, 255]; 16];
                p[..chunk.len()].copy_from_slice(chunk);
                *set.get_mut(i)
                    .ok_or_else(|| malformed("too many inline palettes"))? = Some(p);
            }
            continue;
        }
        let asset = map.asset(name)?;
        if asset.kind != Kind::Palette {
            return Err(malformed(format!("{name} is not a palette")));
        }
        let first = asset.format.palette_index.unwrap_or_default().usize()?;
        let bytes = decode_asset(map, charmaps, rom, name)?.decoded;
        match asset.format.palette_format.as_deref().unwrap_or("rgb444") {
            "rgb444" => {
                if bytes.is_empty() || bytes.len() % 32 != 0 || bytes.len() / 32 + first > PALETTES
                {
                    return Err(malformed(format!(
                        "{name}: rgb444 palettes are 32-byte records"
                    )));
                }
                let mut padded = vec![0u8; 512];
                padded[..bytes.len()].copy_from_slice(&bytes);
                let parsed = ColorPalettes::parse(&padded)?;
                for i in 0..bytes.len() / 32 {
                    set[first + i] = Some(*parsed.palette(i as u8)?);
                }
            }
            "rgb444-4color" => {
                if bytes.is_empty() || bytes.len() % 8 != 0 {
                    return Err(malformed(format!(
                        "{name}: rgb444-4color palettes are 8-byte records"
                    )));
                }
                let count = bytes.len() / 8;
                let needed = first
                    .checked_add(count)
                    .ok_or_else(|| malformed(format!("{name}: palette_index overflow")))?;
                if needed > set.len() {
                    set.resize(needed, None);
                }
                for (i, chunk) in bytes.chunks_exact(8).enumerate() {
                    let mut p = [[0, 0, 0, 255]; 16];
                    let mut flat = [0u8; 16];
                    Pixel16Format::Rgb444
                        .decode_words_into(chunk, Endian::Little, &mut flat)
                        .map_err(|e| malformed(e.to_string()))?;
                    for c in 0..4 {
                        p[c] = [
                            flat[c * 4],
                            flat[c * 4 + 1],
                            flat[c * 4 + 2],
                            flat[c * 4 + 3],
                        ];
                    }
                    set[first + i] = Some(p);
                }
            }
            "mono-lut" => {
                // Two bytes per palette: four 3-bit shade selections (port 20+2p).
                if bytes.is_empty() || bytes.len() % 2 != 0 || bytes.len() / 2 + first > PALETTES {
                    return Err(malformed(format!("{name}: mono LUTs are 2-byte records")));
                }
                let levels: Vec<usize> = match &asset.format.shades {
                    Some(l) if l.len() == 8 && l.iter().all(|v| *v < 16) => {
                        l.iter().map(|v| usize::from(*v)).collect()
                    }
                    Some(_) => return Err(malformed(format!("{name}: shades are 8 levels 0-15"))),
                    None => (0..8).map(|i| i * 15 / 7).collect(),
                };
                for (i, pair) in bytes.chunks(2).enumerate() {
                    let mut p = [[0, 0, 0, 255]; 16];
                    for (c, color) in p.iter_mut().enumerate().take(4) {
                        let shade = (pair[c / 2] >> (4 * (c % 2))) & 7;
                        let g = (255 - levels[usize::from(shade)] * 17) as u8;
                        *color = [g, g, g, 255];
                    }
                    set[first + i] = Some(p);
                }
            }
            other => return Err(malformed(format!("{name}: palette format {other:?}"))),
        }
    }
    Ok(set)
}

fn decode_inline_palette(
    inline: &crate::map::InlinePalette,
    index: usize,
    asset_id: &str,
) -> Result<[Rgba; 16]> {
    let parsed = inline
        .colors
        .iter()
        .map(|c| parse_rgb(c))
        .collect::<Result<Vec<_>>>()?;
    let chunk = parsed.chunks(16).nth(index).ok_or_else(|| {
        malformed(format!(
            "{asset_id}: inline palette index {index} not provided"
        ))
    })?;
    let mut pal = [[0, 0, 0, 255]; 16];
    pal[..chunk.len()].copy_from_slice(chunk);
    Ok(pal)
}

pub(crate) fn preview_palette(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    colors: usize,
) -> Result<[Rgba; 16]> {
    let index = asset.format.palette_index.unwrap_or_default().usize()?;
    if let Some(name) = asset.relations.palette.as_deref() {
        if let Some(inline) = asset.inline_palettes.get(name) {
            let pal = decode_inline_palette(inline, index, &asset.id)?;
            return Ok(fallback_if_all_black(pal, colors));
        }
        if has_palette_target(map, name) {
            let set = palette_colors(map, charmaps, rom, &[name])?;
            let pal = set.get(index).copied().flatten().ok_or_else(|| {
                malformed(format!(
                    "{}: preview palette {index} not provided",
                    asset.id
                ))
            })?;
            return Ok(fallback_if_all_black(pal, colors));
        }
    }
    if let Some(inline) = asset.inline_palettes.get("preview") {
        let pal = decode_inline_palette(inline, index, &asset.id)?;
        return Ok(fallback_if_all_black(pal, colors));
    }
    Ok(grayscale(colors))
}

/// A tile set's decoded tiles plus the geometry used to draw it as a sheet.
pub struct TileSheet {
    pub format: TileFormat,
    pub columns: usize,
    pub palette: [Rgba; 16],
    pub tiles: Vec<[u8; 64]>,
}

fn tile_sheet(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], asset: &Asset) -> Result<TileSheet> {
    let format = tile_format(asset)?;
    let data = decode_asset(map, charmaps, rom, &asset.id)?.decoded;
    if data.is_empty() || data.len() % format.bytes_per_tile() != 0 {
        return Err(malformed(format!(
            "{}: not a whole number of tiles",
            asset.id
        )));
    }
    let tiles = (0..format.tile_count(data.len()))
        .map(|i| decode_tile(&data, i * format.bytes_per_tile(), format))
        .collect::<Result<Vec<_>>>()?;
    Ok(TileSheet {
        format,
        columns: asset.format.width.map_or(Ok(16), |w| w.usize())?.max(1),
        palette: preview_palette(map, charmaps, rom, asset, format.colors())?,
        tiles,
    })
}

fn blank(width: usize, height: usize, fill: Rgba) -> Result<Image> {
    let mut rgba =
        Image::try_rgba_buffer(width as u32, height as u32, MAX_IMAGE_BYTES, "asset image")?;
    for _ in 0..width * height {
        rgba.extend_from_slice(&fill);
    }
    Image::try_new(width as u32, height as u32, rgba)
}

fn put(image: &mut Image, x: usize, y: usize, c: Rgba) {
    let at = (y * image.width as usize + x) * 4;
    image.rgba[at..at + 4].copy_from_slice(&c);
}

fn get(image: &Image, x: usize, y: usize) -> Rgba {
    let at = (y * image.width as usize + x) * 4;
    [
        image.rgba[at],
        image.rgba[at + 1],
        image.rgba[at + 2],
        image.rgba[at + 3],
    ]
}

/// Parse a caller-supplied palette override buffer into 16 RGBA colours.
///
/// Accepts 8 bytes (single 4-color RGB444 palette), 32 bytes (single RGB444
/// palette), 512 bytes (16x RGB444 palettes, taking palette 0), 64 bytes
/// (16x RGBA), 16 bytes (4x RGBA), or 2 bytes (monochrome LUT).
pub fn parse_palette_override(bytes: &[u8]) -> Result<[Rgba; 16]> {
    match bytes.len() {
        8 => {
            let mut out = [[0, 0, 0, 255]; 16];
            let mut flat = [0u8; 16];
            Pixel16Format::Rgb444
                .decode_words_into(bytes, Endian::Little, &mut flat)
                .map_err(|e| malformed(e.to_string()))?;
            for c in 0..4 {
                out[c] = [
                    flat[c * 4],
                    flat[c * 4 + 1],
                    flat[c * 4 + 2],
                    flat[c * 4 + 3],
                ];
            }
            Ok(out)
        }
        32 => {
            let mut padded = vec![0u8; 512];
            padded[..32].copy_from_slice(bytes);
            let parsed = ColorPalettes::parse(&padded)?;
            parsed.palette(0).copied()
        }
        512 => {
            let parsed = ColorPalettes::parse(bytes)?;
            parsed.palette(0).copied()
        }
        64 | 16 => {
            let mut out = [[0, 0, 0, 255]; 16];
            for (i, chunk) in bytes.chunks_exact(4).enumerate() {
                out[i] = [chunk[0], chunk[1], chunk[2], chunk[3]];
            }
            Ok(out)
        }
        2 => {
            let mut out = [[0, 0, 0, 255]; 16];
            for (c, color) in out.iter_mut().enumerate().take(4) {
                let shade = (bytes[c / 2] >> (4 * (c % 2))) & 7;
                let level = usize::from(shade) * 15 / 7;
                let g = (255 - level * 17) as u8;
                *color = [g, g, g, 255];
            }
            Ok(out)
        }
        other => Err(malformed(format!(
            "palette_override must be 8 (rgb444-4color), 32 (rgb444), 512 (16x rgb444), 64 (16x rgba), 16 (4x rgba), or 2 (mono-lut) bytes; got {other}"
        ))),
    }
}

/// Render a set of palettes as an 8x8-pixel-per-swatch image with `cols` colours per row (1..=16).
pub fn render_palette_swatch_cols(set: &[Option<[Rgba; 16]>], cols: usize) -> Result<Image> {
    let rows: Vec<_> = set.iter().flatten().collect();
    if rows.is_empty() {
        return Err(malformed("palette has no colours"));
    }
    let cols = cols.clamp(1, 16);
    let w: usize = cols * 8;
    let h = rows
        .len()
        .checked_mul(8)
        .ok_or_else(|| malformed("swatch height overflow"))?;
    let w_u32 = u32::try_from(w).map_err(|_| malformed("swatch width overflow"))?;
    let h_u32 = u32::try_from(h).map_err(|_| malformed("swatch height overflow"))?;
    let mut rgba = Image::try_rgba_buffer(w_u32, h_u32, MAX_IMAGE_BYTES, "swatch")?;
    rgba.resize(w * h * 4, 0);
    let mut flat_palette = Vec::with_capacity(rows.len() * cols);
    for row in &rows {
        flat_palette.extend_from_slice(&row[..cols]);
    }
    let layout = PaletteSwatchLayout::new(cols as u32, 8);
    fk_render_palette_swatch_into(&flat_palette, layout, &mut rgba)
        .map_err(|e| malformed(e.to_string()))?;
    Image::try_new(w_u32, h_u32, rgba)
}

/// Render a palette asset's swatch image using its format's colour count (4 for `rgb444-4color`, 16 otherwise).
pub fn render_palette_swatch_for(asset: &Asset, set: &[Option<[Rgba; 16]>]) -> Result<Image> {
    let cols = match asset.format.palette_format.as_deref() {
        Some("rgb444-4color") => 4,
        _ => 16,
    };
    render_palette_swatch_cols(set, cols)
}

/// Render a set of 16-colour hardware palettes as an 8x8-pixel-per-swatch image.
pub fn render_palette_swatch(set: &[Option<[Rgba; 16]>]) -> Result<Image> {
    render_palette_swatch_cols(set, 16)
}

/// Render decoded tile bytes as a sheet with optional palette override and
/// column-count override; cells past the last tile are transparent.
pub fn render_tiles_with_options(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    decoded: &[u8],
    palette_override: Option<&[u8]>,
    tiles_per_row: Option<u32>,
) -> Result<Image> {
    let format = tile_format(asset)?;
    let bpt = format.bytes_per_tile();
    if decoded.is_empty() || !decoded.len().is_multiple_of(bpt) {
        return Err(malformed(format!(
            "{}: not a whole number of tiles",
            asset.id
        )));
    }
    let tiles = (0..format.tile_count(decoded.len()))
        .map(|i| decode_tile(decoded, i * bpt, format))
        .collect::<Result<Vec<_>>>()?;
    let palette = if let Some(ov) = palette_override.filter(|b| !b.is_empty()) {
        parse_palette_override(ov)?
    } else {
        preview_palette(map, charmaps, rom, asset, format.colors())?
    };
    let columns = match tiles_per_row {
        Some(n) if n > 0 => n as usize,
        _ => asset.format.width.map_or(Ok(16), |w| w.usize())?.max(1),
    };
    let rows = tiles.len().div_ceil(columns);
    let width = columns
        .checked_mul(8)
        .ok_or_else(|| malformed(format!("{}: tile preview width overflow", asset.id)))?;
    let height = rows
        .checked_mul(8)
        .ok_or_else(|| malformed(format!("{}: tile preview height overflow", asset.id)))?;
    let w_u32 = u32::try_from(width)
        .map_err(|_| malformed(format!("{}: tile preview width overflow", asset.id)))?;
    let h_u32 = u32::try_from(height)
        .map_err(|_| malformed(format!("{}: tile preview height overflow", asset.id)))?;
    let mut rgba = Image::try_rgba_buffer(w_u32, h_u32, MAX_IMAGE_BYTES, "tiles")?;
    rgba.resize(Image::rgba_len(w_u32, h_u32)?, 0);
    let blit = IndexedTileBlit::default();
    for (i, tile) in tiles.iter().enumerate() {
        let (tx, ty) = ((i % columns) * 8, (i / columns) * 8);
        blit_indexed_tile_8x8(
            &mut rgba, w_u32, h_u32, tx as i64, ty as i64, tile, &palette, &blit,
        )
        .map_err(|e| malformed(e.to_string()))?;
    }
    Image::try_new(w_u32, h_u32, rgba)
}

/// Tiles as a sheet (`format.width` columns, default 16) in the preview
/// palette; cells past the last tile are transparent.
pub fn render_tiles(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Image> {
    let asset = map.asset(id)?;
    let decoded = decode_asset(map, charmaps, rom, id)?.decoded;
    render_tiles_with_options(map, charmaps, rom, asset, &decoded, None, None)
}

/// VRAM tile slots populated by a tilemap's tile relations.
struct Vram {
    format: TileFormat,
    slots: BTreeMap<usize, [u8; 64]>,
}

fn vram(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], asset: &Asset) -> Result<Vram> {
    let mut slots = BTreeMap::new();
    let mut format = None;
    for t in &asset.relations.tiles {
        let tiles = map.asset(&t.id)?;
        let sheet = tile_sheet(map, charmaps, rom, tiles)?;
        if format.is_some_and(|f| f != sheet.format) {
            return Err(malformed(format!("{}: mixed tile formats", asset.id)));
        }
        format = Some(sheet.format);
        let (at, skip) = (t.at.usize()?, t.skip.usize()?);
        for (i, tile) in sheet.tiles.into_iter().enumerate().skip(skip) {
            let slot = at + i - skip;
            if slot >= TILE_SLOTS {
                return Err(malformed(format!("{}: tile slot {slot} beyond VRAM", t.id)));
            }
            slots.insert(slot, tile);
        }
    }
    Ok(Vram {
        format: format.ok_or_else(|| malformed(format!("{}: tilemap needs tiles", asset.id)))?,
        slots,
    })
}

struct Cells {
    width: usize,
    height: usize,
    entries: Vec<MapEntry>,
}

fn cells(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], asset: &Asset) -> Result<Cells> {
    let f = &asset.format;
    let width = f
        .width
        .ok_or_else(|| malformed(format!("{}: tilemap width", asset.id)))?
        .usize()?;
    let height = f
        .height
        .ok_or_else(|| malformed(format!("{}: tilemap height", asset.id)))?
        .usize()?;
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return Err(malformed(format!("{}: tilemap dimensions", asset.id)));
    }
    let data = decode_asset(map, charmaps, rom, &asset.id)?.decoded;
    let color = f.color.unwrap_or(true);
    let base = f.tile_base.unwrap_or_default().0 as u16;
    let n = width * height;
    let entries = match f.entry.as_deref().unwrap_or("ws-word") {
        "ws-word" => {
            if data.len() < n * 2 {
                return Err(malformed(format!(
                    "{}: map shorter than {n} words",
                    asset.id
                )));
            }
            data.chunks_exact(2)
                .take(n)
                .map(|w| {
                    MapEntry::from_word(u16::from_le_bytes([w[0], w[1]]).wrapping_add(base), color)
                })
                .collect()
        }
        "byte" => {
            if data.len() < n {
                return Err(malformed(format!(
                    "{}: map shorter than {n} bytes",
                    asset.id
                )));
            }
            let attributes = f.attributes.unwrap_or_default().0 as u16;
            data.iter()
                .take(n)
                .map(|&b| MapEntry::from_word((u16::from(b) + base) | attributes, color))
                .collect()
        }
        "index12-flip" => {
            if data.len() < n * 2 {
                return Err(malformed(format!(
                    "{}: map shorter than {n} words",
                    asset.id
                )));
            }
            let palette = f.palette_index.unwrap_or_default().0 as u8 & 15;
            data.chunks_exact(2)
                .take(n)
                .map(|w| {
                    let w = u16::from_le_bytes([w[0], w[1]]);
                    MapEntry {
                        tile: (w & 0xfff).wrapping_add(base) & 0xfff,
                        palette,
                        bank: false,
                        h_flip: w & 0x4000 != 0,
                        v_flip: w & 0x8000 != 0,
                    }
                })
                .collect()
        }
        other => return Err(malformed(format!("{}: map entry {other:?}", asset.id))),
    };
    Ok(Cells {
        width,
        height,
        entries,
    })
}

fn scene_palettes(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
    colors: usize,
) -> Result<PaletteSet> {
    let names: Vec<&str> = asset
        .relations
        .palette
        .iter()
        .chain(&asset.relations.palettes)
        .map(String::as_str)
        .filter(|name| has_palette_target(map, name))
        .collect();
    if names.is_empty() {
        return Ok(vec![Some(grayscale(colors)); PALETTES]);
    }
    let mut set = palette_colors(map, charmaps, rom, &names)?;
    for pal in set.iter_mut().flatten() {
        *pal = fallback_if_all_black(*pal, colors);
    }
    Ok(set)
}

fn cell_pixel(vram: &Vram, e: MapEntry, x: usize, y: usize) -> Option<u8> {
    let tile = vram.slots.get(&usize::from(e.tile))?;
    let sx = if e.h_flip { 7 - x } else { x };
    let sy = if e.v_flip { 7 - y } else { y };
    Some(tile[sy * 8 + sx])
}

/// One tilemap rendered opaquely at its own size (missing tiles are magenta).
pub fn render_tilemap(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Image> {
    let asset = map.asset(id)?;
    let c = cells(map, charmaps, rom, asset)?;
    let v = vram(map, charmaps, rom, asset)?;
    let pals = scene_palettes(map, charmaps, rom, asset, v.format.colors())?;
    let mut image = blank(c.width * 8, c.height * 8, [255, 0, 255, 255])?;
    for (i, e) in c.entries.iter().enumerate() {
        if let (Some(tile), Some(pal)) = (
            v.slots.get(&usize::from(e.tile)),
            pals[usize::from(e.palette)],
        ) {
            let opts = IndexedTileBlit {
                h_flip: e.h_flip,
                v_flip: e.v_flip,
                palette_base: 0,
                transparent_zero: false,
            };
            blit_indexed_tile_8x8(
                &mut image.rgba,
                image.width,
                image.height,
                ((i % c.width) * 8) as i64,
                ((i / c.width) * 8) as i64,
                tile,
                &pal,
                &opts,
            )
            .map_err(|err| malformed(err.to_string()))?;
        }
    }
    Ok(image)
}

/// Hardware sprite records of a sprite table (WSdev Display/Sprites).
pub(crate) fn sprite_records(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    asset: &Asset,
) -> Result<Vec<Sprite>> {
    if asset.kind != Kind::SpriteTable {
        return Err(malformed(format!("{} is not a sprite table", asset.id)));
    }
    match asset.format.entry.as_deref().unwrap_or("ws-oam") {
        "ws-oam" => {}
        other => return Err(malformed(format!("{}: sprite entry {other:?}", asset.id))),
    }
    let data = decode_asset(map, charmaps, rom, &asset.id)?.decoded;
    let count = asset
        .format
        .count
        .map_or(Ok(data.len() / 4), |c| c.usize())?;
    if count > 128
        || data.len() < count * 4
        || (asset.format.count.is_none() && data.len() % 4 != 0)
    {
        return Err(malformed(format!(
            "{}: sprite tables hold up to 128 four-byte records",
            asset.id
        )));
    }
    data.chunks_exact(4)
        .take(count)
        .map(Sprite::parse)
        .collect()
}

/// One sprite with the tiles and palettes its table relates.
struct Placed<'a> {
    sprite: Sprite,
    vram: &'a Vram,
    palettes: &'a PaletteSet,
}

/// The winning sprite pixel at each display position: the first record (in
/// sprite-RAM order) with an opaque pixel there, at most 32 sprites per line.
/// Returns colour and priority.
fn sprite_plane(placed: &[Placed], window: Option<Window>) -> Vec<Option<(Rgba, bool)>> {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let mut plane = vec![None; w * h];
    for (y, row) in plane.chunks_exact_mut(w).enumerate() {
        let on_line: Vec<&Placed> = placed
            .iter()
            .filter(|p| (y as u8).wrapping_sub(p.sprite.y) < 8)
            .take(32)
            .collect();
        for (x, out) in row.iter_mut().enumerate() {
            let inside = window.map(|win| {
                (usize::from(win.x0)..=usize::from(win.x1)).contains(&x)
                    && (usize::from(win.y0)..=usize::from(win.y1)).contains(&y)
            });
            for p in &on_line {
                let s = p.sprite;
                let dx = usize::from((x as u8).wrapping_sub(s.x));
                if dx >= 8 || inside.is_some_and(|i| i != s.inside_window) {
                    continue;
                }
                let dy = usize::from((y as u8).wrapping_sub(s.y));
                let e = MapEntry {
                    tile: s.tile,
                    palette: s.palette,
                    bank: false,
                    h_flip: s.h_flip,
                    v_flip: s.v_flip,
                };
                let (Some(index), Some(pal)) = (
                    cell_pixel(p.vram, e, dx, dy),
                    p.palettes[usize::from(s.palette)],
                ) else {
                    continue;
                };
                if transparent(s.palette, index, p.vram.format) {
                    continue;
                }
                *out = Some((pal[usize::from(index)], s.high_priority));
                break;
            }
        }
    }
    plane
}

fn draw_layer(
    image: &mut Image,
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    layer: &Layer,
) -> Result<()> {
    let asset = map.asset(&layer.tilemap)?;
    let c = cells(map, charmaps, rom, asset)?;
    let v = vram(map, charmaps, rom, asset)?;
    let pals = scene_palettes(map, charmaps, rom, asset, v.format.colors())?;
    for (i, e) in c.entries.iter().enumerate() {
        let Some(pal) = pals[usize::from(e.palette)] else {
            continue;
        };
        for y in 0..8 {
            for x in 0..8 {
                let Some(index) = cell_pixel(&v, *e, x, y) else {
                    continue;
                };
                if transparent(e.palette, index, v.format) {
                    continue;
                }
                let mut px = layer.x + (i % c.width * 8 + x) as i32;
                let mut py = layer.y + (i / c.width * 8 + y) as i32;
                if layer.wrap {
                    px = px.rem_euclid(256);
                    py = py.rem_euclid(256);
                }
                if (0..WIDTH as i32).contains(&px) && (0..HEIGHT as i32).contains(&py) {
                    put(image, px as usize, py as usize, pal[usize::from(index)]);
                }
            }
        }
    }
    Ok(())
}

fn draw_sprites(image: &mut Image, plane: &[Option<(Rgba, bool)>], high: bool) {
    for (i, p) in plane.iter().enumerate() {
        if let Some((c, h)) = p {
            if *h == high {
                put(image, i % WIDTH as usize, i / WIDTH as usize, *c);
            }
        }
    }
}

/// Sprites of a screen's tables, in sprite-RAM order, with their tiles and palettes.
fn screen_sprites(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    tables: &[SpriteLayer],
    window: Option<Window>,
) -> Result<Vec<Option<(Rgba, bool)>>> {
    let mut resources = Vec::new();
    for t in tables {
        let asset = map.asset(&t.table)?;
        let mut sprites = sprite_records(map, charmaps, rom, asset)?;
        for s in &mut sprites {
            s.x = (i32::from(s.x) + t.x).rem_euclid(256) as u8;
            s.y = (i32::from(s.y) + t.y).rem_euclid(256) as u8;
        }
        let v = vram(map, charmaps, rom, asset)?;
        let pals = scene_palettes(map, charmaps, rom, asset, v.format.colors())?;
        resources.push((sprites, v, pals));
    }
    let placed: Vec<Placed> = resources
        .iter()
        .flat_map(|(sprites, vram, palettes)| {
            sprites.iter().map(move |&sprite| Placed {
                sprite,
                vram,
                palettes,
            })
        })
        .collect();
    Ok(sprite_plane(&placed, window))
}

/// A composed 224x144 screen with hardware transparency: back colour,
/// screen-1 layers, low-priority sprites, screen-2 layers, high-priority
/// sprites (WSdev Display, Display/Sprites).
pub fn render_screen(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Image> {
    let screen = map
        .screens
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| malformed(format!("unknown screen {id:?}")))?;
    let back = screen
        .back_color
        .as_deref()
        .map_or(Ok([0, 0, 0, 255]), parse_rgb)?;
    let mut image = blank(WIDTH as usize, HEIGHT as usize, back)?;
    let plane = screen_sprites(map, charmaps, rom, &screen.sprites, screen.sprite_window)?;
    for layer in screen.layers.iter().filter(|l| l.screen != Some(2)) {
        draw_layer(&mut image, map, charmaps, rom, layer)?;
    }
    draw_sprites(&mut image, &plane, false);
    for layer in screen.layers.iter().filter(|l| l.screen == Some(2)) {
        draw_layer(&mut image, map, charmaps, rom, layer)?;
    }
    draw_sprites(&mut image, &plane, true);
    Ok(image)
}

/// One sprite table alone on the display (transparent elsewhere).
pub fn render_sprites(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Image> {
    let table = SpriteLayer {
        table: id.to_owned(),
        x: 0,
        y: 0,
    };
    let plane = screen_sprites(map, charmaps, rom, std::slice::from_ref(&table), None)?;
    let mut image = blank(WIDTH as usize, HEIGHT as usize, [0, 0, 0, 0])?;
    draw_sprites(&mut image, &plane, false);
    draw_sprites(&mut image, &plane, true);
    Ok(image)
}

pub(crate) fn nearest(palette: &[Rgba], colors: usize, c: Rgba, original: u8) -> (u8, bool) {
    if palette[usize::from(original)][..3] == c[..3] {
        return (original, true);
    }
    let slice = &palette[..colors.min(palette.len())];
    let Some(idx) = nearest_palette_index(c, slice, PaletteDistanceMetric::Rgb) else {
        return (0, false);
    };
    (idx as u8, slice[idx][..3] == c[..3])
}

/// New decoded payloads (by tile asset id) and the count of approximated pixels.
pub type TileEdits = (BTreeMap<String, Vec<u8>>, usize);

/// Map an edited tile sheet back to tile bytes (same layout as `render_tiles`).
pub fn unrender_tiles(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
    image: &Image,
) -> Result<TileEdits> {
    let asset = map.asset(id)?;
    let sheet = tile_sheet(map, charmaps, rom, asset)?;
    let rows = sheet.tiles.len().div_ceil(sheet.columns);
    // A counted tile set may change size: any whole number of sheet rows.
    let counted = matches!(
        asset.format.header.as_deref(),
        Some("u16-count" | "u16-tile-count" | "u16-word-count" | "u16-byte-length")
    );
    let width_ok = image.width as usize == sheet.columns * 8;
    let rows_ok = if counted {
        image.height.is_multiple_of(8)
    } else {
        image.height as usize == rows * 8
    };
    if !(width_ok && rows_ok) {
        return Err(malformed(format!(
            "{id}: image must be {}x{} like the extracted sheet{}",
            sheet.columns * 8,
            rows * 8,
            if counted {
                " (or any whole number of rows)"
            } else {
                ""
            }
        )));
    }
    if !counted {
        for i in sheet.tiles.len()..rows * sheet.columns {
            let (tx, ty) = (i % sheet.columns * 8, i / sheet.columns * 8);
            if (0..64).any(|p| get(image, tx + p % 8, ty + p / 8)[3] != 0) {
                return Err(malformed(format!(
                    "{id}: sheet padding outside the tile count must stay transparent"
                )));
            }
        }
    }
    // A counted set reads every cell; others keep their tile count.
    let cells = if counted {
        image.height as usize / 8 * sheet.columns
    } else {
        sheet.tiles.len()
    };
    let blank = [0u8; 64];
    let mut approx = 0;
    let mut out = Vec::new();
    let mut kept = 0;
    for i in 0..cells {
        let tile = sheet.tiles.get(i).unwrap_or(&blank);
        let (tx, ty) = (i % sheet.columns * 8, i / sheet.columns * 8);
        let padding =
            i >= sheet.tiles.len() && (0..64).all(|p| get(image, tx + p % 8, ty + p / 8)[3] == 0);
        if padding {
            out.extend(encode_tile(&blank, sheet.format));
            continue;
        }
        let mut indices = [0u8; 64];
        for (p, slot) in indices.iter_mut().enumerate() {
            let (v, exact) = nearest(
                &sheet.palette,
                sheet.format.colors(),
                get(image, tx + p % 8, ty + p / 8),
                tile[p],
            );
            approx += usize::from(!exact);
            *slot = v;
        }
        // Blank cells past the original tiles only pad the last sheet row.
        if i < sheet.tiles.len() || indices != blank {
            kept = i + 1;
        }
        out.extend(encode_tile(&indices, sheet.format));
    }
    out.truncate(kept * sheet.format.bytes_per_tile());
    Ok((BTreeMap::from([(id.to_owned(), out)]), approx))
}

/// Map an edited tilemap image back onto the tiles it uses. The map words are
/// unchanged; a tile drawn by several cells must receive identical pixels.
pub fn unrender_tilemap(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
    image: &Image,
) -> Result<TileEdits> {
    let edits = unrender_tilemap_with(map, charmaps, rom, id, image, false)?;
    Ok((edits.payloads, edits.approximated))
}

/// A free tile used by `--allocate`: tiles asset id, tile index, VRAM slot,
/// and the cells now drawing it.
pub(crate) type Allocation = (String, usize, usize, Vec<usize>);

/// One edited version of a tile and the cells that draw it.
type TileVersion = ([u8; 64], Vec<usize>);

/// Result of a tilemap image edit.
pub(crate) struct MapEdits {
    pub payloads: BTreeMap<String, Vec<u8>>,
    pub approximated: usize,
    /// Free tiles used: (tiles asset id, tile index, VRAM slot, cells).
    pub allocated: Vec<Allocation>,
}

/// One tile relation of a tilemap: which VRAM slots its tiles occupy.
struct Loaded {
    id: String,
    at: usize,
    skip: usize,
    count: usize,
}

/// Set a cell's tile slot in the stored map entry, keeping its other bits.
fn set_cell_tile(asset: &Asset, data: &mut [u8], cell: usize, slot: usize) -> Result<()> {
    let f = &asset.format;
    let base = f.tile_base.unwrap_or_default().0 as u16;
    let color = f.color.unwrap_or(true);
    let refuse = || {
        malformed(format!(
            "{}: cell {cell} cannot address tile slot {slot}",
            asset.id
        ))
    };
    let slot16 = u16::try_from(slot).map_err(|_| refuse())?;
    match f.entry.as_deref().unwrap_or("ws-word") {
        "ws-word" => {
            if slot >= if color { 1024 } else { 512 } {
                return Err(refuse());
            }
            let at = cell * 2;
            let word = u16::from_le_bytes([data[at], data[at + 1]]).wrapping_add(base);
            let word = (word & !0x21ff) | (slot16 & 0x1ff) | ((slot16 & 0x200) << 4);
            data[at..at + 2].copy_from_slice(&word.wrapping_sub(base).to_le_bytes());
        }
        "byte" => {
            data[cell] =
                u8::try_from(slot16.checked_sub(base).ok_or_else(refuse)?).map_err(|_| refuse())?;
        }
        "index12-flip" => {
            if slot >= 4096 {
                return Err(refuse());
            }
            let at = cell * 2;
            let word = u16::from_le_bytes([data[at], data[at + 1]]);
            let index = slot16.wrapping_sub(base) & 0xfff;
            data[at..at + 2].copy_from_slice(&((word & 0xf000) | index).to_le_bytes());
        }
        other => return Err(malformed(format!("{}: map entry {other:?}", asset.id))),
    }
    Ok(())
}

pub(crate) fn unrender_tilemap_with(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
    image: &Image,
    allocate: bool,
) -> Result<MapEdits> {
    let asset = map.asset(id)?;
    let c = cells(map, charmaps, rom, asset)?;
    let v = vram(map, charmaps, rom, asset)?;
    let pals = scene_palettes(map, charmaps, rom, asset, v.format.colors())?;
    if image.width as usize != c.width * 8 || image.height as usize != c.height * 8 {
        return Err(malformed(format!(
            "{id}: image must be {}x{} like the extracted tilemap",
            c.width * 8,
            c.height * 8
        )));
    }
    // Every cell's edited tile, grouped by the slot it draws.
    let mut versions: BTreeMap<usize, Vec<TileVersion>> = BTreeMap::new();
    let mut approximated = 0;
    for (i, e) in c.entries.iter().enumerate() {
        let slot = usize::from(e.tile);
        let (Some(original), Some(pal)) = (v.slots.get(&slot), pals[usize::from(e.palette)]) else {
            continue;
        };
        let mut tile = *original;
        for y in 0..8 {
            for x in 0..8 {
                let sx = if e.h_flip { 7 - x } else { x };
                let sy = if e.v_flip { 7 - y } else { y };
                let px = get(image, i % c.width * 8 + x, i / c.width * 8 + y);
                let (value, exact) = nearest(&pal, v.format.colors(), px, original[sy * 8 + sx]);
                approximated += usize::from(!exact);
                tile[sy * 8 + sx] = value;
            }
        }
        let list = versions.entry(slot).or_default();
        match list.iter_mut().find(|(t, _)| *t == tile) {
            Some((_, cells)) => cells.push(i),
            None => list.push((tile, vec![i])),
        }
    }
    // Tile relations in load order; the last loader of a slot owns it.
    let mut loaded = Vec::new();
    for t in &asset.relations.tiles {
        let tiles = map.asset(&t.id)?;
        let format = tile_format(tiles)?;
        let n = decode_asset(map, charmaps, rom, &t.id)?.decoded.len() / format.bytes_per_tile();
        loaded.push(Loaded {
            id: t.id.clone(),
            at: t.at.usize()?,
            skip: t.skip.usize()?,
            count: n,
        });
    }
    let owner = |slot: usize| {
        loaded
            .iter()
            .rev()
            .find(|l| slot >= l.at && slot < l.at + l.count.saturating_sub(l.skip))
    };
    // Free tiles reachable from this map: declared free indices whose slot is
    // owned by their own relation and drawn by no cell.
    let used: std::collections::BTreeSet<usize> = versions.keys().copied().collect();
    let mut free: Vec<(String, usize, usize)> = Vec::new();
    for l in &loaded {
        for r in map.asset(&l.id)?.format.free_tiles.iter().flatten() {
            let (first, count) = (r.first.usize()?, r.count.usize()?);
            for index in first..first.saturating_add(count).min(l.count) {
                if index < l.skip {
                    continue;
                }
                let slot = l.at + index - l.skip;
                if !used.contains(&slot) && owner(slot).is_some_and(|o| o.id == l.id) {
                    free.push((l.id.clone(), index, slot));
                }
            }
        }
    }
    free.dedup();
    let mut edited: BTreeMap<usize, [u8; 64]> = BTreeMap::new();
    let mut words = None;
    let mut allocated = Vec::new();
    let mut next_free = free.into_iter();
    for (slot, mut list) in versions {
        if list.len() > 1 && !allocate {
            return Err(malformed(format!(
                "{id}: tile slot {slot} is drawn by cells {} and {} with different edits; \
                 edit only cells with unique tiles, replace the tiles asset, or use --allocate \
                 with declared free_tiles",
                list[0].1[0], list[1].1[0]
            )));
        }
        // The version equal to the original keeps the slot, else the most used one.
        let original = v.slots.get(&slot).copied();
        let keep = list
            .iter()
            .position(|(t, _)| Some(*t) == original)
            .unwrap_or_else(|| {
                (0..list.len())
                    .max_by_key(|&k| (list[k].1.len(), std::cmp::Reverse(k)))
                    .unwrap_or(0)
            });
        let (tile, _) = list.swap_remove(keep);
        edited.insert(slot, tile);
        for (tile, cells) in list {
            let (tiles_id, index, new_slot) = next_free.next().ok_or_else(|| {
                malformed(format!(
                    "{id}: no declared free tile left for a new version of tile slot {slot} \
                     (cells {cells:?}); declare free_tiles on a tiles asset this map loads"
                ))
            })?;
            let data = match &mut words {
                Some(d) => d,
                None => words.insert(decode_asset(map, charmaps, rom, id)?.decoded),
            };
            for &cell in &cells {
                set_cell_tile(asset, data, cell, new_slot)?;
            }
            edited.insert(new_slot, tile);
            allocated.push((tiles_id, index, new_slot, cells));
        }
    }
    let mut payloads = BTreeMap::new();
    if let Some(d) = words {
        payloads.insert(id.to_owned(), d);
    }
    // Later relations overwrite earlier ones in VRAM: the last loader owns a slot.
    let mut owned = std::collections::BTreeSet::new();
    for t in asset.relations.tiles.iter().rev() {
        let tiles = map.asset(&t.id)?;
        let format = tile_format(tiles)?;
        let mut data = decode_asset(map, charmaps, rom, &t.id)?.decoded;
        let (at, skip) = (t.at.usize()?, t.skip.usize()?);
        let mut changed = false;
        for (slot, tile) in &edited {
            if *slot < at || owned.contains(slot) {
                continue;
            }
            let index = slot - at + skip;
            let start = index * format.bytes_per_tile();
            if start + format.bytes_per_tile() > data.len() {
                continue;
            }
            owned.insert(*slot);
            let bytes = encode_tile(tile, format);
            if data[start..start + bytes.len()] != bytes[..] {
                data[start..start + bytes.len()].copy_from_slice(&bytes);
                changed = true;
            }
        }
        if changed {
            payloads.insert(t.id.clone(), data);
        }
    }
    Ok(MapEdits {
        payloads,
        approximated,
        allocated,
    })
}

/// Pixel format for options-aware tile sheets and composite tilemap rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TilePixelFormat {
    Bpp1,
    Bpp2Planar,
    Bpp4Planar,
    Bpp4Packed,
}

impl TilePixelFormat {
    /// Parse a format string (`1bpp`, `2bpp-planar`, `4bpp-planar`, `4bpp-packed`,
    /// or `ws.tiles.*` aliases).
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "ws.tiles.2bpp-planar" | "2bpp-planar" | "2bpp" => Ok(Self::Bpp2Planar),
            "ws.tiles.4bpp-planar" | "4bpp-planar" => Ok(Self::Bpp4Planar),
            "ws.tiles.4bpp-packed" | "4bpp-packed" => Ok(Self::Bpp4Packed),
            "ws.tiles.1bpp" | "1bpp" => Ok(Self::Bpp1),
            other => Err(malformed(format!(
                "unsupported pixel_format {other:?}; expected 1bpp, 2bpp-planar, 4bpp-planar, or 4bpp-packed"
            ))),
        }
    }

    /// Derive the pixel format from an asset's metadata (reusing [`tile_format`] for 2bpp/4bpp).
    pub fn from_asset(asset: &Asset) -> Result<Self> {
        let default_bpp = if asset.kind == Kind::Font { 1 } else { 2 };
        if asset.format.bpp.unwrap_or(default_bpp) == 1 {
            return Ok(Self::Bpp1);
        }
        match tile_format(asset)? {
            TileFormat::Bpp2 => Ok(Self::Bpp2Planar),
            TileFormat::Bpp4Planar => Ok(Self::Bpp4Planar),
            TileFormat::Bpp4Packed => Ok(Self::Bpp4Packed),
        }
    }

    pub const fn bytes_per_tile(self) -> usize {
        match self {
            Self::Bpp1 => 8,
            Self::Bpp2Planar => 16,
            Self::Bpp4Planar | Self::Bpp4Packed => 32,
        }
    }

    pub const fn colors(self) -> usize {
        match self {
            Self::Bpp1 => 2,
            Self::Bpp2Planar => 4,
            Self::Bpp4Planar | Self::Bpp4Packed => 16,
        }
    }

    pub const fn is_4bpp(self) -> bool {
        matches!(self, Self::Bpp4Planar | Self::Bpp4Packed)
    }

    /// Decode all whole 8x8 tiles from `data`.
    pub fn decode_tiles(self, data: &[u8]) -> Result<Vec<[u8; 64]>> {
        let bpt = self.bytes_per_tile();
        let count = data.len() / bpt;
        if count == 0 {
            return Err(malformed(format!(
                "decoded tile data ({} bytes) is shorter than one {bpt}-byte tile",
                data.len()
            )));
        }
        let mut tiles = Vec::with_capacity(count);
        for i in 0..count {
            let off = i * bpt;
            let tile = match self {
                Self::Bpp1 => {
                    let mut px = [0u8; 64];
                    unpack_planar_tile_8x8_into(
                        &data[off..off + 8],
                        PlanarPlanes::One,
                        BitOrder::MsbFirst,
                        &mut px,
                    )
                    .map_err(|e| malformed(e.to_string()))?;
                    px
                }
                Self::Bpp2Planar => decode_tile(data, off, TileFormat::Bpp2)?,
                Self::Bpp4Planar => decode_tile(data, off, TileFormat::Bpp4Planar)?,
                Self::Bpp4Packed => decode_tile(data, off, TileFormat::Bpp4Packed)?,
            };
            tiles.push(tile);
        }
        Ok(tiles)
    }
}

/// Parse a tile arrangement string (`linear`, `1x2`, `2x2`, `2x2-col`).
pub fn parse_tile_order(raw: Option<&str>) -> Result<Arrangement> {
    match raw.map(str::trim) {
        None | Some("") | Some("linear") => Ok(Arrangement::PLAIN),
        Some("1x2") => Ok(Arrangement::TALL),
        Some("2x2") => Ok(Arrangement::GLYPH_ROW),
        Some("2x2-col") => Ok(Arrangement::GLYPH_COLUMN),
        Some(other) => Err(malformed(format!(
            "unsupported tile_order {other:?}; expected linear, 1x2, 2x2, or 2x2-col"
        ))),
    }
}

/// Default grayscale 16-entry RGBA palette for `colors` (2, 4, or 16).
pub fn grayscale_rgba(colors: usize) -> [Rgba; 16] {
    grayscale(colors)
}

/// Layout and memory bounds for [`render_tiles_arranged`].
#[derive(Debug, Clone, Copy)]
pub struct TileArrangeOptions {
    pub arrangement: Arrangement,
    /// Desired sheet width in 8px tiles (clamped cleanly to `1..=max_tiles_dim`).
    pub tiles_per_row: u32,
    pub transparent_zero: bool,
    /// Maximum width in 8px tiles (e.g. 128 => 1024 px).
    pub max_tiles_dim: u32,
    pub max_image_bytes: usize,
}

/// Render decoded tiles grouped according to `options.arrangement` (`linear`, `1x2`, `2x2`,
/// `2x2-col`), clamping output width cleanly to `options.max_tiles_dim * 8`.
pub fn render_tiles_arranged(
    tiles: &[[u8; 64]],
    palette: &[Rgba; 16],
    options: TileArrangeOptions,
) -> Result<Image> {
    let tw = options.arrangement.tiles_wide.max(1) as usize;
    let th = options.arrangement.tiles_high.max(1) as usize;
    let group = tw * th;
    let cell_count = tiles.len().div_ceil(group);
    let max_tiles = options.max_tiles_dim.max(1);
    let clamped_tiles = options.tiles_per_row.clamp(1, max_tiles) as usize;
    let cols = (clamped_tiles / tw).max(1).min(cell_count.max(1));
    let cw = u32::try_from(
        tw.checked_mul(8)
            .ok_or_else(|| malformed("tile sheet width overflow"))?,
    )
    .map_err(|_| malformed("tile sheet width overflow"))?;
    let ch = u32::try_from(
        th.checked_mul(8)
            .ok_or_else(|| malformed("tile sheet height overflow"))?,
    )
    .map_err(|_| malformed("tile sheet height overflow"))?;
    let cols_u32 = u32::try_from(cols).map_err(|_| malformed("tile sheet width overflow"))?;
    if cell_count == 0 {
        let width = cols_u32
            .checked_mul(cw)
            .ok_or_else(|| malformed("tile sheet width overflow"))?;
        let _ = Image::try_rgba_buffer(width, 0, options.max_image_bytes, "tile sheet")?;
        return Image::try_new(width, 0, Vec::new());
    }

    let mut eff_pal = *palette;
    if options.transparent_zero {
        eff_pal[0] = [0, 0, 0, 0];
    }
    let blit = IndexedTileBlit::default();
    let layout = GridAtlasLayout {
        cell_width: cw,
        cell_height: ch,
        columns: cols_u32,
        padding: 0,
        scale: 1,
        max_bytes: options.max_image_bytes,
    };
    compose_grid_atlas(cell_count, &layout, [0, 0, 0, 0], |cell_idx, cell_rgba| {
        for sub in 0..group {
            let Some(tile) = tiles.get(cell_idx * group + sub) else {
                break;
            };
            let (tx, ty) = match options.arrangement.order {
                Order::RowMajor => (sub % tw, sub / tw),
                Order::ColumnMajor => (sub / th, sub % th),
            };
            blit_indexed_tile_8x8(
                cell_rgba,
                cw,
                ch,
                (tx * 8) as i64,
                (ty * 8) as i64,
                tile,
                &eff_pal,
                &blit,
            )?;
        }
        Ok(())
    })
    .map_err(|e| match e {
        PackError::LimitExceeded { requested, limit } => Error::ResourceLimit {
            resource: "tile sheet",
            requested: requested as u64,
            limit: limit as u64,
        },
        other => malformed(other.to_string()),
    })
}

/// Optional overrides for [`render_tilemap_with_options`].
#[derive(Debug, Default, Clone, Copy)]
pub struct TilemapRenderOptions<'a> {
    pub palette_id: Option<&'a str>,
    pub palette_index: Option<u8>,
    pub transparent_zero: bool,
}

/// Render a mapped tilemap asset with optional palette and `transparent_zero` overrides.
pub fn render_tilemap_with_options(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
    options: TilemapRenderOptions<'_>,
) -> Result<Image> {
    let asset = map.asset(id)?;
    let c = cells(map, charmaps, rom, asset)?;
    let v = vram(map, charmaps, rom, asset)?;
    let pals = if let Some(pal_id) = options.palette_id.filter(|s| !s.is_empty()) {
        let mut set = palette_colors(map, charmaps, rom, &[pal_id])?;
        for pal in set.iter_mut().flatten() {
            *pal = fallback_if_all_black(*pal, v.format.colors());
        }
        set
    } else {
        scene_palettes(map, charmaps, rom, asset, v.format.colors())?
    };
    let fallback_pal = pals
        .iter()
        .copied()
        .flatten()
        .next()
        .unwrap_or_else(|| grayscale(v.format.colors()));
    let mut image = blank(c.width * 8, c.height * 8, [255, 0, 255, 255])?;
    for (i, e) in c.entries.iter().enumerate() {
        let Some(tile) = v.slots.get(&usize::from(e.tile)) else {
            continue;
        };
        let mut pal = if let Some(idx) = options.palette_index {
            pals.get(usize::from(idx.min(15)))
                .copied()
                .flatten()
                .unwrap_or(fallback_pal)
        } else {
            pals.get(usize::from(e.palette))
                .copied()
                .flatten()
                .unwrap_or(fallback_pal)
        };
        if options.transparent_zero {
            pal[0] = [0, 0, 0, 0];
        }
        let opts = IndexedTileBlit {
            h_flip: e.h_flip,
            v_flip: e.v_flip,
            palette_base: 0,
            transparent_zero: false,
        };
        blit_indexed_tile_8x8(
            &mut image.rgba,
            image.width,
            image.height,
            ((i % c.width) * 8) as i64,
            ((i / c.width) * 8) as i64,
            tile,
            &pal,
            &opts,
        )
        .map_err(|err| malformed(err.to_string()))?;
    }
    Ok(image)
}

/// Parameters for [`render_tilemap_composite`].
#[derive(Debug, Clone, Copy)]
pub struct TilemapCompositeParams<'a> {
    pub tm_asset: Option<&'a Asset>,
    pub tm_bytes: &'a [u8],
    pub ts_asset: Option<&'a Asset>,
    pub ts_bytes: &'a [u8],
    pub palette_id: Option<&'a str>,
    pub width_tiles: Option<u32>,
    pub height_tiles: Option<u32>,
    pub pixel_format: Option<&'a str>,
    pub color: Option<bool>,
    pub transparent_zero: bool,
    pub tile_base: u32,
    pub palette_offset: u8,
    pub max_tiles_dim: u32,
    pub max_image_bytes: usize,
}

/// Composite a WonderSwan 16-bit tilemap buffer with a tileset buffer and optional palette.
///
/// Decodes map words with [`ws_gfx::MapEntry::from_word`], resolving the 10-bit (color)
/// or 9-bit (mono) VRAM tile index before subtracting `tile_base`.
pub fn render_tilemap_composite(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    params: TilemapCompositeParams<'_>,
) -> Result<Image> {
    if params.tm_bytes.len() < 2 {
        return Err(malformed(format!(
            "tilemap data ({} bytes) has no 16-bit entries",
            params.tm_bytes.len()
        )));
    }
    let word_count = params.tm_bytes.len() / 2;

    let format = if let Some(raw) = params.pixel_format {
        TilePixelFormat::parse(raw)?
    } else if let Some(asset) = params.ts_asset {
        TilePixelFormat::from_asset(asset)?
    } else {
        TilePixelFormat::Bpp2Planar
    };
    let tiles = format.decode_tiles(params.ts_bytes)?;
    let color = params
        .color
        .or_else(|| params.tm_asset.and_then(|a| a.format.color))
        .unwrap_or(format.is_4bpp());

    let max_dim = params.max_tiles_dim.max(1);
    let default_w = params
        .tm_asset
        .and_then(|a| a.format.width)
        .and_then(|w| w.usize().ok())
        .and_then(|w| u32::try_from(w).ok())
        .filter(|&w| w > 0)
        .unwrap_or(32);
    let width_tiles = params.width_tiles.unwrap_or(default_w).clamp(1, max_dim);

    let default_h = params
        .tm_asset
        .and_then(|a| a.format.height)
        .and_then(|h| h.usize().ok())
        .and_then(|h| u32::try_from(h).ok())
        .filter(|&h| h > 0)
        .unwrap_or_else(|| (word_count.div_ceil(width_tiles as usize) as u32).max(1));
    let height_tiles = params.height_tiles.unwrap_or(default_h).clamp(1, max_dim);

    // Resolve palettes (explicit palette_id -> tilemap relations -> tileset relation -> grayscale).
    let mut palettes: [Option<[Rgba; 16]>; PALETTES] = [None; PALETTES];
    let explicit_palette = params.palette_id.filter(|s| !s.is_empty());
    let pal_names: Vec<&str> = if let Some(id) = explicit_palette {
        vec![id]
    } else if let Some(asset) = params.tm_asset.filter(|a| !a.relations.palettes.is_empty()) {
        asset
            .relations
            .palettes
            .iter()
            .map(String::as_str)
            .filter(|name| has_palette_target(map, name))
            .collect()
    } else if let Some(p) = params
        .tm_asset
        .and_then(|a| a.relations.palette.as_deref())
        .filter(|name| has_palette_target(map, name))
    {
        vec![p]
    } else if let Some(p) = params
        .ts_asset
        .and_then(|a| a.relations.palette.as_deref())
        .filter(|name| has_palette_target(map, name))
    {
        vec![p]
    } else {
        Vec::new()
    };

    if !pal_names.is_empty() {
        let loaded_pals = palette_colors(map, charmaps, rom, &pal_names)?;
        for (dst, src) in palettes.iter_mut().zip(loaded_pals) {
            *dst = src.map(|p| fallback_if_all_black(p, format.colors()));
        }
    }
    let fallback_pal = palettes
        .iter()
        .copied()
        .flatten()
        .next()
        .unwrap_or_else(|| grayscale(format.colors()));

    let px_w = width_tiles * 8;
    let px_h = height_tiles * 8;
    let mut rgba = Image::try_rgba_buffer(px_w, px_h, params.max_image_bytes, "tilemap composite")?;
    let total_bytes = Image::rgba_len(px_w, px_h)?;
    rgba.resize(total_bytes, 0);

    let tile_base = params.tile_base as usize;
    let pal_offset = params.palette_offset & 0x0f;
    let total_cells = (width_tiles as usize) * (height_tiles as usize);

    for cell in 0..total_cells.min(word_count) {
        let word = u16::from_le_bytes([params.tm_bytes[cell * 2], params.tm_bytes[cell * 2 + 1]]);
        let entry = MapEntry::from_word(word, color);
        let pal_idx = entry.palette.wrapping_add(pal_offset) & 0x0f;
        let tile_idx = usize::from(entry.tile)
            .saturating_sub(tile_base)
            .min(tiles.len() - 1);
        let tile = &tiles[tile_idx];
        let pal = palettes[usize::from(pal_idx)].unwrap_or(fallback_pal);

        let bx = (cell % width_tiles as usize) * 8;
        let by = (cell / width_tiles as usize) * 8;
        let opts = IndexedTileBlit {
            h_flip: entry.h_flip,
            v_flip: entry.v_flip,
            palette_base: 0,
            transparent_zero: params.transparent_zero,
        };
        blit_indexed_tile_8x8(
            &mut rgba, px_w, px_h, bx as i64, by as i64, tile, &pal, &opts,
        )
        .map_err(|err| malformed(err.to_string()))?;
    }

    Image::try_new(px_w, px_h, rgba)
}

/// Cell coordinate `(col, row)` in a tilemap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct TileCellPos {
    pub col: usize,
    pub row: usize,
}

/// Usage summary for one tile index referenced by a tilemap.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TileUsageEntry {
    pub tile: u16,
    pub count: usize,
    pub cells: Vec<TileCellPos>,
}

/// Shared vs. unique tile audit for a tilemap asset.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TileUsageReport {
    pub id: String,
    pub width: usize,
    pub height: usize,
    pub upright_rotated: bool,
    pub total_cells: usize,
    pub distinct_tiles: usize,
    pub shared_count: usize,
    pub unique_count: usize,
    pub shared_tiles: Vec<TileUsageEntry>,
    pub unique_tiles: Vec<TileUsageEntry>,
}

/// Audit how many tilemap cells reference each tile index, separating shared
/// tiles (`count > 1`) from unique tiles (`count == 1`).
pub fn tile_usage(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
) -> Result<TileUsageReport> {
    tile_usage_with(map, charmaps, rom, id, false)
}

/// Like [`tile_usage`], optionally transforming reported `(col, row)` coordinates
/// by 90 degrees CCW when `upright` is true and the ROM header declares vertical
/// orientation, matching `--upright` extracted PNGs.
pub fn tile_usage_with(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
    upright: bool,
) -> Result<TileUsageReport> {
    let asset = map.asset(id)?;
    if asset.kind != Kind::Tilemap {
        return Err(malformed(format!("{id} is not a tilemap")));
    }
    let c = cells(map, charmaps, rom, asset)?;
    let rotate = upright && is_vertical_rom(rom);
    let (out_width, out_height) = if rotate {
        (c.height, c.width)
    } else {
        (c.width, c.height)
    };
    let mut by_tile: BTreeMap<u16, Vec<TileCellPos>> = BTreeMap::new();
    for (idx, entry) in c.entries.iter().enumerate() {
        let col = idx % c.width;
        let row = idx / c.width;
        let pos = if rotate {
            TileCellPos {
                col: row,
                row: c.width - 1 - col,
            }
        } else {
            TileCellPos { col, row }
        };
        by_tile.entry(entry.tile).or_default().push(pos);
    }
    let mut shared_tiles = Vec::new();
    let mut unique_tiles = Vec::new();
    for (tile, mut positions) in by_tile {
        if rotate {
            positions.sort_by_key(|p| (p.row, p.col));
        }
        let count = positions.len();
        let entry = TileUsageEntry {
            tile,
            count,
            cells: positions,
        };
        if count > 1 {
            shared_tiles.push(entry);
        } else {
            unique_tiles.push(entry);
        }
    }
    shared_tiles.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tile.cmp(&b.tile)));
    unique_tiles.sort_by_key(|e| e.tile);
    let distinct_tiles = shared_tiles.len() + unique_tiles.len();
    let shared_count = shared_tiles.len();
    let unique_count = unique_tiles.len();
    Ok(TileUsageReport {
        id: asset.id.clone(),
        width: out_width,
        height: out_height,
        upright_rotated: rotate,
        total_cells: c.entries.len(),
        distinct_tiles,
        shared_count,
        unique_count,
        shared_tiles,
        unique_tiles,
    })
}

/// Returns `true` when `rom` has a valid WonderSwan header declaring vertical orientation.
pub fn is_vertical_rom(rom: &[u8]) -> bool {
    ws_rom::Header::parse(rom)
        .ok()
        .is_some_and(|h| h.orientation() == ws_rom::Orientation::Vertical)
}

/// Rotate an RGBA8 image 90 degrees counter-clockwise (native vertical WonderSwan -> upright).
pub fn rotate_ccw_90(image: &Image) -> Result<Image> {
    let w = image.width as usize;
    let h = image.height as usize;
    let new_w = image.height;
    let new_h = image.width;
    let mut rgba = Image::try_rgba_buffer(new_w, new_h, MAX_IMAGE_BYTES, "rotated image")?;
    rgba.resize(Image::rgba_len(new_w, new_h)?, 0);
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst_x = y;
            let dst_y = w - 1 - x;
            let dst = (dst_y * h + dst_x) * 4;
            rgba[dst..dst + 4].copy_from_slice(&image.rgba[src..src + 4]);
        }
    }
    Image::try_new(new_w, new_h, rgba)
}

/// Rotate an RGBA8 image 90 degrees clockwise (upright -> native vertical WonderSwan).
pub fn rotate_cw_90(image: &Image) -> Result<Image> {
    let w = image.width as usize;
    let h = image.height as usize;
    let new_w = image.height;
    let new_h = image.width;
    let mut rgba = Image::try_rgba_buffer(new_w, new_h, MAX_IMAGE_BYTES, "rotated image")?;
    rgba.resize(Image::rgba_len(new_w, new_h)?, 0);
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst_x = h - 1 - y;
            let dst_y = x;
            let dst = (dst_y * h + dst_x) * 4;
            rgba[dst..dst + 4].copy_from_slice(&image.rgba[src..src + 4]);
        }
    }
    Image::try_new(new_w, new_h, rgba)
}
