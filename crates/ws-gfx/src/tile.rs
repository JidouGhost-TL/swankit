//! Tile formats: <https://ws.nesdev.org/wiki/Display/Tile_Data>.
use crate::{image, invalid};
use formatkit_core::{bytes_at, Error, Image, Reader, Result};
use formatkit_pixel::{
    blit_indexed_tile_8x8, BitOrder, IndexPolicy, IndexedTileBlit, NibbleOrder, PackError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileFormat {
    Bpp2,
    Bpp4Planar,
    Bpp4Packed,
}

impl TileFormat {
    pub const fn id(self) -> formatkit_catalog::FormatId {
        match self {
            Self::Bpp2 => crate::catalog::TILE_2BPP,
            Self::Bpp4Planar => crate::catalog::TILE_4BPP_PLANAR,
            Self::Bpp4Packed => crate::catalog::TILE_4BPP_PACKED,
        }
    }
    pub const fn bytes_per_tile(self) -> usize {
        match self {
            Self::Bpp2 => 16,
            _ => 32,
        }
    }
    pub const fn colors(self) -> usize {
        match self {
            Self::Bpp2 => 4,
            _ => 16,
        }
    }
    pub const fn tile_count(self, bytes: usize) -> usize {
        bytes / self.bytes_per_tile()
    }
}

/// Decode one 8x8 tile. Rows interleave planes; bit 7 is the leftmost pixel.
/// Packed 4bpp stores the left pixel in the high nibble.
pub fn decode_tile(data: &[u8], offset: usize, format: TileFormat) -> Result<[u8; 64]> {
    let mut reader = Reader::new(data);
    reader.skip(offset)?;
    let bytes = reader.bytes(format.bytes_per_tile())?;
    let mut indices = [0; 64];
    match format {
        TileFormat::Bpp4Packed => {
            formatkit_pixel::unpack_4bpp_into(bytes, NibbleOrder::HighFirst, &mut indices)
                .map_err(|_| invalid("packed tile bytes", bytes.len()))?;
        }
        TileFormat::Bpp2 | TileFormat::Bpp4Planar => {
            let planes = if format == TileFormat::Bpp2 {
                formatkit_pixel::PlanarPlanes::Two
            } else {
                formatkit_pixel::PlanarPlanes::Four
            };
            formatkit_pixel::unpack_planar_tile_8x8_into(
                bytes,
                planes,
                BitOrder::MsbFirst,
                &mut indices,
            )
            .map_err(|_| invalid("planar tile bytes", bytes.len()))?;
        }
    }
    Ok(indices)
}

/// Encode one 8x8 tile of palette indices: the exact inverse of
/// [`decode_tile`] (index bits above the format's depth are dropped).
pub fn encode_tile(indices: &[u8; 64], format: TileFormat) -> Vec<u8> {
    let mut out = vec![0u8; format.bytes_per_tile()];
    match format {
        TileFormat::Bpp4Packed => {
            formatkit_pixel::pack_4bpp_into(
                indices,
                NibbleOrder::HighFirst,
                IndexPolicy::Mask,
                &mut out,
            )
            .expect("a packed tile has 64 pixels and 32 bytes");
        }
        TileFormat::Bpp2 | TileFormat::Bpp4Planar => {
            let planes = if format == TileFormat::Bpp2 {
                formatkit_pixel::PlanarPlanes::Two
            } else {
                formatkit_pixel::PlanarPlanes::Four
            };
            formatkit_pixel::pack_planar_tile_8x8_into(
                indices,
                planes,
                BitOrder::MsbFirst,
                IndexPolicy::Mask,
                &mut out,
            )
            .expect("a planar tile has 64 pixels and 16 or 32 bytes");
        }
    }
    out
}

/// Blit one 8x8 tile into a tightly packed 256-byte RGBA slice through `palette`.
pub fn blit_tile_into(indices: &[u8; 64], palette: &[[u8; 4]], dst: &mut [u8]) -> Result<()> {
    blit_indexed_tile_8x8(
        dst,
        8,
        8,
        0,
        0,
        indices,
        palette,
        &IndexedTileBlit::default(),
    )
    .map_err(|e| match e {
        PackError::IndexOutOfRange { value, .. } => {
            invalid("tile palette index", usize::from(value))
        }
        _ => invalid("tile RGBA bytes", dst.len()),
    })
}

/// Render an individual tile through an owner-selected RGBA palette.
pub fn render_tile(indices: &[u8; 64], palette: &[[u8; 4]]) -> Result<Image> {
    let mut rgba = Image::try_rgba_buffer(8, 8, 256, "tile RGBA bytes")?;
    formatkit_pixel::apply_palette(indices.iter().map(|&i| i as usize), &mut rgba, |i| {
        palette
            .get(i)
            .copied()
            .ok_or_else(|| invalid("tile palette index", i))
    })?;
    Image::try_new(8, 8, rgba)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    RowMajor,
    ColumnMajor,
}

/// Consecutive tiles grouped into a cell, including 8x16 and 16x16 glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrangement {
    pub tiles_wide: u32,
    pub tiles_high: u32,
    pub order: Order,
}

impl Arrangement {
    pub const PLAIN: Self = Self {
        tiles_wide: 1,
        tiles_high: 1,
        order: Order::RowMajor,
    };
    pub const TALL: Self = Self {
        tiles_wide: 1,
        tiles_high: 2,
        order: Order::RowMajor,
    };
    pub const GLYPH_ROW: Self = Self {
        tiles_wide: 2,
        tiles_high: 2,
        order: Order::RowMajor,
    };
    pub const GLYPH_COLUMN: Self = Self {
        tiles_wide: 2,
        tiles_high: 2,
        order: Order::ColumnMajor,
    };
}

#[derive(Debug, Clone, Copy)]
pub struct AtlasLayout {
    pub arrangement: Arrangement,
    pub columns: u32,
    pub scale: u32,
    pub max_bytes: usize,
}

/// Render complete tiles. An incomplete source tile returns an error;
/// unused cells are opaque black, matching the Java atlas renderer.
pub fn render_atlas(
    data: &[u8],
    format: TileFormat,
    palette: &[[u8; 4]],
    layout: AtlasLayout,
) -> Result<Image> {
    if data.is_empty() || !data.len().is_multiple_of(format.bytes_per_tile()) {
        return Err(invalid("atlas tile bytes", data.len()));
    }
    render_indexed_atlas(format.tile_count(data.len()), palette, layout, |tile| {
        decode_tile(data, tile * format.bytes_per_tile(), format)
    })
}

/// Render complete 8-byte monochrome tiles with the same arrangement as a hardware atlas.
pub fn render_mono_atlas(data: &[u8], palette: &[[u8; 4]], layout: AtlasLayout) -> Result<Image> {
    if data.is_empty() || !data.len().is_multiple_of(8) {
        return Err(invalid("atlas tile bytes", data.len()));
    }
    render_indexed_atlas(data.len() / 8, palette, layout, |tile| {
        let bytes = bytes_at(data, tile * 8, 8)?;
        let mut indices = [0; 64];
        formatkit_pixel::unpack_1bpp_into(bytes, BitOrder::MsbFirst, &mut indices)
            .map_err(|_| invalid("monochrome tile bytes", bytes.len()))?;
        Ok(indices)
    })
}

fn render_indexed_atlas(
    count: usize,
    palette: &[[u8; 4]],
    layout: AtlasLayout,
    decode: impl Fn(usize) -> Result<[u8; 64]>,
) -> Result<Image> {
    let a = layout.arrangement;
    if a.tiles_wide == 0 || a.tiles_high == 0 || layout.columns == 0 || layout.scale == 0 {
        return Err(invalid("atlas dimensions", 0));
    }
    let overflow = || Error::ResourceLimit {
        resource: "atlas dimensions",
        requested: u64::MAX,
        limit: layout.max_bytes as u64,
    };
    let tpc = (a.tiles_wide as usize)
        .checked_mul(a.tiles_high as usize)
        .ok_or_else(overflow)?;
    let rows = count.div_ceil(tpc).div_ceil(layout.columns as usize);
    let cw = a
        .tiles_wide
        .checked_mul(8)
        .and_then(|n| n.checked_mul(layout.scale))
        .ok_or_else(overflow)?;
    let ch = a
        .tiles_high
        .checked_mul(8)
        .and_then(|n| n.checked_mul(layout.scale))
        .ok_or_else(overflow)?;
    let width = layout.columns.checked_mul(cw).ok_or_else(overflow)?;
    let height = u32::try_from(rows)
        .ok()
        .and_then(|n| n.checked_mul(ch))
        .ok_or_else(overflow)?;
    let mut out = image(width, height, layout.max_bytes, [0, 0, 0, 255])?;
    if layout.scale == 1 {
        let blit = IndexedTileBlit::default();
        for tile in 0..count {
            let indices = decode(tile)?;
            let cell = tile / tpc;
            let i = tile % tpc;
            let (cx, cy) = match a.order {
                Order::RowMajor => (i % a.tiles_wide as usize, i / a.tiles_wide as usize),
                Order::ColumnMajor => (i / a.tiles_high as usize, i % a.tiles_high as usize),
            };
            let tx = cell % layout.columns as usize * cw as usize + cx * 8;
            let ty = cell / layout.columns as usize * ch as usize + cy * 8;
            blit_indexed_tile_8x8(
                &mut out.rgba,
                width,
                height,
                tx as i64,
                ty as i64,
                &indices,
                palette,
                &blit,
            )
            .map_err(|e| match e {
                PackError::IndexOutOfRange { value, .. } => {
                    invalid("tile palette index", usize::from(value))
                }
                _ => invalid("atlas blit", tile),
            })?;
        }
    } else {
        let mut dst = formatkit_pixel::RgbaViewMut::new(&mut out.rgba, width, height)
            .map_err(|_| invalid("atlas blit", 0))?;
        let mut tile_rgba = [0u8; 256];
        let options = formatkit_pixel::BlitOptions {
            scale: layout.scale,
            ..formatkit_pixel::BlitOptions::default()
        };
        for tile in 0..count {
            let indices = decode(tile)?;
            let cell = tile / tpc;
            let i = tile % tpc;
            let (cx, cy) = match a.order {
                Order::RowMajor => (i % a.tiles_wide as usize, i / a.tiles_wide as usize),
                Order::ColumnMajor => (i / a.tiles_high as usize, i % a.tiles_high as usize),
            };
            let tx = cell % layout.columns as usize * cw as usize + cx * 8 * layout.scale as usize;
            let ty = cell / layout.columns as usize * ch as usize + cy * 8 * layout.scale as usize;
            blit_tile_into(&indices, palette, &mut tile_rgba)?;
            let src = formatkit_pixel::RgbaView::new(&tile_rgba, 8, 8)
                .map_err(|_| invalid("atlas blit", tile))?;
            formatkit_pixel::blit_rgba(&mut dst, tx as u32, ty as u32, src, options)
                .map_err(|_| invalid("atlas blit", tile))?;
        }
    }
    Ok(out)
}
