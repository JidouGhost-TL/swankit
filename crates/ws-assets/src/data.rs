//! Stored ranges and codecs. Codec grammars belong to `ws-compress`.
use crate::map::{Asset, Codec, Kind, Num};
use crate::text::Charmaps;
use crate::{malformed, AssetMap};
use formatkit_core::{bytes_at, Result};
use ws_compress::{
    byte_lzss_ring8, counted_word_lz, dict16_rle, dpcm_4bit_nibble, dpcm_4bit_sm, dpcm_6bit,
    flag16_distance11, huffman_lsb_table256, huffman_static, lz16_cmd_neg16, lz44, lz77_var8_msb,
    lz_bit8_msb, lz_bits_16, lz_cmd8_d12_zero, lz_command16_lsb, lz_rle_7f, lz_rle_pat, lz_tile_7b,
    lz_u8_zero, lz_word16_msb, lz_word_counted, lzs2, lzss_11_5, lzss_11_5_direct, lzss_12,
    lzss_12_4_msb, lzss_12_ext, lzss_bandai_g, lzss_be_units, lzss_msb_distance12, lzss_ring16,
    lzss_token_be, lzss_token_be_msb11, lzss_u16_zero, lzss_u8_neg12_zero, map_pair24_rle,
    map_row_rle, map_word16_rle, mask16_fill, nibble_eg1_rle, nibble_lzss_ring8, nibble_word_rle,
    okumura, planar_rle, planar_rle_len16, rle16_bit15, rle2_double_byte, rle_77ee, rle_bit7_ff,
    rle_lz4_cmd, rle_pcm_00, rle_word_7b, rowdict_rle, strided_rle, tile_2x2_bits, tile_xor_pack,
    tiledict_rle, tilemap_2bit, tilemap_word_rle, unary16_lz_rle_inc, wave_4bit_packed,
    word_rle_00, word_rle_flag, zero_rle16, BitOrder, MAX_DECODED,
};

/// Upper bound on the decoded bytes of one asset.
pub const MAX_ASSET_BYTES: usize = 4 * 1024 * 1024;

/// An asset's stored range and decoded payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub offset: usize,
    /// Stored bytes, including a codec terminator and any container framing.
    pub length: usize,
    /// Decoded (uncompressed) payload.
    pub decoded: Vec<u8>,
}

/// Fixed-size framing bytes stripped during decode so replacement can
/// re-attach them verbatim around the re-encoded payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AssetFraming {
    /// Leading container bytes stripped before codec decode (`codec_params.header_bytes`).
    pub codec_header: Vec<u8>,
    /// Trailing container bytes stripped after codec decode (`codec_params.trailer_bytes`).
    pub codec_trailer: Vec<u8>,
    /// Leading decoded framing bytes stripped after codec decode (`format.header_bytes`).
    pub format_header: Vec<u8>,
    /// Trailing decoded framing bytes stripped after codec decode (`format.trailer_bytes`).
    pub format_trailer: Vec<u8>,
    /// Codec-internal stream header tag/flags word captured during decode so
    /// replacement preserves it instead of zeroing it.
    pub codec_tag: Option<u16>,
    /// External ROM-backed codec dictionary/tree table captured during decode
    /// so replacement can re-encode without requiring an inline copy.
    pub codec_table: Option<Vec<u8>>,
}

fn lzss_u16_params(asset: &Asset) -> Result<(u16, lzss_u16_zero::Prehistory)> {
    let p = &asset.codec_params;
    let destination = p
        .destination
        .and_then(|n| u16::try_from(n.0).ok())
        .ok_or_else(|| malformed(format!("{}: LZSS needs destination u16", asset.id)))?;
    let policy = match p.prehistory.as_deref() {
        Some("low5-prefix") => lzss_u16_zero::Prehistory::Low5Prefix,
        Some("low8-prefix") => lzss_u16_zero::Prehistory::Low8Prefix,
        Some("zero-until-start") => lzss_u16_zero::Prehistory::ZeroUntilStart,
        _ => {
            return Err(malformed(format!(
                "{}: LZSS needs a known prehistory policy",
                asset.id
            )))
        }
    };
    Ok((destination, policy))
}

fn lzss12_params(asset: &Asset) -> Result<(usize, &[u8])> {
    let p = &asset.codec_params;
    let size = p
        .decoded_length
        .ok_or_else(|| malformed(format!("{}: LZSS needs decoded_length", asset.id)))?
        .usize()?;
    if size > MAX_ASSET_BYTES {
        return Err(malformed(format!("{}: decoded asset too large", asset.id)));
    }
    let history = p.history.as_deref().ok_or_else(|| {
        malformed(format!(
            "{}: LZSS needs explicit history (possibly empty)",
            asset.id
        ))
    })?;
    if history.len() > 4096 {
        return Err(malformed(format!(
            "{}: LZSS history exceeds 4096 bytes",
            asset.id
        )));
    }
    Ok((size, history))
}

fn lzss12_ext_params(asset: &Asset) -> Result<(usize, &[u8])> {
    let p = &asset.codec_params;
    let size = p
        .decoded_length
        .ok_or_else(|| malformed(format!("{}: ws-lzss-12-ext needs decoded_length", asset.id)))?
        .usize()?;
    if size > MAX_ASSET_BYTES {
        return Err(malformed(format!("{}: decoded asset too large", asset.id)));
    }
    let history = p.history.as_deref().unwrap_or(&[]);
    if history.len() > 4096 {
        return Err(malformed(format!(
            "{}: LZSS history exceeds 4096 bytes",
            asset.id
        )));
    }
    Ok((size, history))
}

fn lzss_be_units_params(asset: &Asset) -> Result<(u8, u8, bool)> {
    let p = &asset.codec_params;
    let unit_size = match p.unit_size {
        Some(n) => u8::try_from(n.0)
            .ok()
            .filter(|&v| matches!(v, 16 | 32))
            .ok_or_else(|| malformed(format!("{}: unit_size must be 16 or 32", asset.id)))?,
        None => 16,
    };
    let source_width = match p.source_width {
        Some(n) => u8::try_from(n.0)
            .ok()
            .filter(|&v| matches!(v, 16 | 32))
            .ok_or_else(|| malformed(format!("{}: source_width must be 16 or 32", asset.id)))?,
        None => 16,
    };
    let clamp_output = p.clamp_output.unwrap_or(false);
    Ok((unit_size, source_width, clamp_output))
}

fn lz_command16_lsb_params(asset: &Asset) -> Result<&[u8]> {
    let history = asset.codec_params.history.as_deref().unwrap_or(&[]);
    if history.len() > 4096 {
        return Err(malformed(format!(
            "{}: LZ history exceeds 4096 bytes",
            asset.id
        )));
    }
    Ok(history)
}

fn lz_rle_pat_params(asset: &Asset) -> Result<usize> {
    let size = asset
        .codec_params
        .decoded_length
        .ok_or_else(|| malformed(format!("{}: ws-lz-rle-pat needs decoded_length", asset.id)))?
        .usize()?;
    if size > MAX_DECODED {
        return Err(malformed(format!("{}: decoded asset too large", asset.id)));
    }
    Ok(size)
}

fn lzss_bandai_g_params(asset: &Asset) -> Result<(u8, usize)> {
    let p = &asset.codec_params;
    let planes = match p.planes {
        Some(n) => u8::try_from(n.0)
            .ok()
            .filter(|&v| matches!(v, 1 | 2))
            .ok_or_else(|| malformed(format!("{}: planes must be 1 or 2", asset.id)))?,
        None => 1,
    };
    if planes == 2 {
        let header_bytes = match p.header_bytes {
            Some(n) => n.usize()?,
            None => 0,
        };
        if header_bytes > 16 {
            return Err(malformed(format!("{}: header_bytes exceeds 16", asset.id)));
        }
        Ok((planes, header_bytes))
    } else {
        Ok((planes, 0))
    }
}

/// Outer container header/trailer byte counts stripped around the compressed
/// stream (before decoding and re-attached around encoded bytes).
fn codec_container_framing_lens(asset: &Asset) -> Result<(usize, usize)> {
    if asset.codec == Codec::Raw {
        return Ok((0, 0));
    }
    let head_len = match asset.codec_params.header_bytes {
        Some(n) => n.usize()?,
        None => 0,
    };
    let tail_len = match asset.codec_params.trailer_bytes {
        Some(n) => n.usize()?,
        None => 0,
    };
    head_len.checked_add(tail_len).ok_or_else(|| {
        malformed(format!(
            "{}: codec_params.header_bytes ({head_len}) + codec_params.trailer_bytes ({tail_len}) overflow",
            asset.id
        ))
    })?;
    Ok((head_len, tail_len))
}

fn huffman_static_params(asset: &Asset) -> Result<(Option<usize>, Option<usize>, Option<usize>)> {
    let p = &asset.codec_params;
    if p.tree.is_none() && p.tree_offset.is_none() {
        return Err(malformed(format!(
            "{}: ws-huffman-static needs codec_params.tree or codec_params.tree_offset",
            asset.id
        )));
    }
    if let Some(ref tree) = p.tree {
        if tree.len() < 2 || tree.len() > 4096 {
            return Err(malformed(format!(
                "{}: ws-huffman-static tree length must be 2..=4096",
                asset.id
            )));
        }
    }
    let tree_offset = match p.tree_offset {
        Some(n) => Some(n.usize()?),
        None => None,
    };
    let tree_length = match p.tree_length {
        Some(n) => {
            let len = n.usize()?;
            if !(2..=4096).contains(&len) {
                return Err(malformed(format!(
                    "{}: ws-huffman-static tree_length must be 2..=4096",
                    asset.id
                )));
            }
            Some(len)
        }
        None => None,
    };
    let decoded_length = match p.decoded_length {
        Some(n) => {
            let sz = n.usize()?;
            if sz > MAX_DECODED {
                return Err(malformed(format!("{}: decoded asset too large", asset.id)));
            }
            Some(sz)
        }
        None => None,
    };
    Ok((tree_offset, tree_length, decoded_length))
}

fn dict_codec_params(
    asset: &Asset,
    codec_name: &str,
    unit_bytes: usize,
) -> Result<(Option<usize>, Option<usize>, Option<usize>)> {
    let p = &asset.codec_params;
    if p.dict.is_none() && p.dict_offset.is_none() {
        return Err(malformed(format!(
            "{}: {codec_name} needs codec_params.dict or codec_params.dict_offset",
            asset.id
        )));
    }
    if let Some(ref dict) = p.dict {
        if dict.len() < unit_bytes {
            return Err(malformed(format!(
                "{}: {codec_name} dict length must be at least {unit_bytes}",
                asset.id
            )));
        }
    }
    let dict_offset = match p.dict_offset {
        Some(n) => Some(n.usize()?),
        None => None,
    };
    let dict_length = match p.dict_length {
        Some(n) => {
            let len = n.usize()?;
            if len < unit_bytes {
                return Err(malformed(format!(
                    "{}: {codec_name} dict_length must be at least {unit_bytes}",
                    asset.id
                )));
            }
            Some(len)
        }
        None => None,
    };
    let decoded_length = match p.decoded_length {
        Some(n) => {
            let sz = n.usize()?;
            if !sz.is_multiple_of(unit_bytes) {
                return Err(malformed(format!(
                    "{}: {codec_name} decoded_length must be a multiple of {unit_bytes}",
                    asset.id
                )));
            }
            if sz > MAX_DECODED {
                return Err(malformed(format!("{}: decoded asset too large", asset.id)));
            }
            Some(sz)
        }
        None => None,
    };
    Ok((dict_offset, dict_length, decoded_length))
}

fn resolve_dict_slice<'a>(
    asset: &'a Asset,
    rom: &'a [u8],
    codec_name: &str,
    unit_bytes: usize,
    dict_offset: Option<usize>,
    dict_length: Option<usize>,
) -> Result<&'a [u8]> {
    if let Some(ref dict) = asset.codec_params.dict {
        return Ok(dict.as_slice());
    }
    let off = dict_offset.ok_or_else(|| {
        malformed(format!(
            "{}: {codec_name} requires dict or dict_offset",
            asset.id
        ))
    })?;
    if let Some(len) = dict_length {
        let end = off.checked_add(len).ok_or_else(|| {
            malformed(format!(
                "{}: {codec_name} dict_offset out of ROM bounds",
                asset.id
            ))
        })?;
        rom.get(off..end).ok_or_else(|| {
            malformed(format!(
                "{}: {codec_name} dict_offset/dict_length out of ROM bounds",
                asset.id
            ))
        })
    } else {
        if off
            .checked_add(unit_bytes)
            .is_none_or(|min_end| min_end > rom.len())
        {
            return Err(malformed(format!(
                "{}: {codec_name} dict_offset out of ROM bounds",
                asset.id
            )));
        }
        rom.get(off..).ok_or_else(|| {
            malformed(format!(
                "{}: {codec_name} dict_offset out of ROM bounds",
                asset.id
            ))
        })
    }
}

fn huffman_lsb_table256_params(asset: &Asset) -> Result<(Option<usize>, usize)> {
    let p = &asset.codec_params;
    if p.dict.is_none() && p.dict_offset.is_none() {
        return Err(malformed(format!(
            "{}: ws-huffman-lsb-table256 needs codec_params.dict or codec_params.dict_offset",
            asset.id
        )));
    }
    if let Some(ref dict) = p.dict {
        if dict.len() != huffman_lsb_table256::TABLE_BYTES {
            return Err(malformed(format!(
                "{}: ws-huffman-lsb-table256 dict length must be {}",
                asset.id,
                huffman_lsb_table256::TABLE_BYTES
            )));
        }
    }
    let dict_offset = match p.dict_offset {
        Some(n) => Some(n.usize()?),
        None => None,
    };
    let dict_length = match p.dict_length {
        Some(n) => {
            let len = n.usize()?;
            if len != huffman_lsb_table256::TABLE_BYTES {
                return Err(malformed(format!(
                    "{}: ws-huffman-lsb-table256 dict_length must be {}",
                    asset.id,
                    huffman_lsb_table256::TABLE_BYTES
                )));
            }
            len
        }
        None => huffman_lsb_table256::TABLE_BYTES,
    };
    Ok((dict_offset, dict_length))
}

fn word_rle_00_params(asset: &Asset) -> Result<Option<usize>> {
    match asset.codec_params.decoded_length {
        Some(n) => {
            let sz = n.usize()?;
            if sz % 2 != 0 {
                return Err(malformed(format!(
                    "{}: ws-word-rle-00 decoded_length must be even",
                    asset.id
                )));
            }
            if sz > MAX_ASSET_BYTES {
                return Err(malformed(format!("{}: decoded asset too large", asset.id)));
            }
            Ok(Some(sz))
        }
        None => Ok(None),
    }
}

fn strided_rle_params(asset: &Asset) -> Result<u8> {
    match asset.codec_params.planes {
        Some(n) => u8::try_from(n.0)
            .ok()
            .filter(|&v| (1..=8).contains(&v))
            .ok_or_else(|| malformed(format!("{}: planes must be 1..=8", asset.id))),
        None => Ok(4),
    }
}

fn lz44_params(asset: &Asset) -> Result<Option<usize>> {
    match asset.codec_params.decoded_length {
        Some(n) => {
            let sz = n.usize()?;
            if sz > MAX_DECODED {
                return Err(malformed(format!("{}: decoded asset too large", asset.id)));
            }
            Ok(Some(sz))
        }
        None => Ok(None),
    }
}

fn rle2_double_byte_params(asset: &Asset) -> Result<u8> {
    match asset.codec_params.planes {
        Some(n) => u8::try_from(n.0)
            .ok()
            .filter(|&v| matches!(v, 1 | 2))
            .ok_or_else(|| malformed(format!("{}: planes must be 1 or 2", asset.id))),
        None => Ok(1),
    }
}

fn check_allowed_params(asset: &Asset, allowed: &[&str]) -> Result<()> {
    let p = &asset.codec_params;
    let container_framing_allowed = asset.codec != Codec::Raw;
    let present: &[(&str, bool)] = &[
        ("decoded_length", p.decoded_length.is_some()),
        ("bit_order", p.bit_order.is_some()),
        ("ring_fill", p.ring_fill.is_some()),
        ("destination", p.destination.is_some()),
        ("prehistory", p.prehistory.is_some()),
        ("history", p.history.is_some()),
        ("unit_size", p.unit_size.is_some()),
        ("source_width", p.source_width.is_some()),
        ("clamp_output", p.clamp_output.is_some()),
        ("planes", p.planes.is_some()),
        ("header_bytes", p.header_bytes.is_some()),
        ("trailer_bytes", p.trailer_bytes.is_some()),
        ("tree", p.tree.is_some()),
        ("tree_offset", p.tree_offset.is_some()),
        ("tree_length", p.tree_length.is_some()),
        ("dict", p.dict.is_some()),
        ("dict_offset", p.dict_offset.is_some()),
        ("dict_length", p.dict_length.is_some()),
    ];
    for &(name, is_set) in present {
        if is_set
            && !allowed.contains(&name)
            && !(container_framing_allowed && matches!(name, "header_bytes" | "trailer_bytes"))
        {
            return Err(malformed(format!(
                "{}: codec_params.{name} is not valid for this codec",
                asset.id
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_codec_params(asset: &Asset) -> Result<()> {
    match asset.codec {
        Codec::Okumura => {
            check_allowed_params(asset, &["decoded_length", "bit_order", "ring_fill"])?;
            okumura_params(asset)?;
        }
        Codec::LzssU16Zero => {
            check_allowed_params(asset, &["destination", "prehistory"])?;
            lzss_u16_params(asset)?;
        }
        Codec::Lzss12 => {
            check_allowed_params(asset, &["decoded_length", "history"])?;
            lzss12_params(asset)?;
        }
        Codec::Lzss12Ext | Codec::LzssMsbDistance12 => {
            check_allowed_params(asset, &["decoded_length", "history"])?;
            lzss12_ext_params(asset)?;
        }
        Codec::LzCommand16Lsb => {
            check_allowed_params(asset, &["history"])?;
            lz_command16_lsb_params(asset)?;
        }
        Codec::LzssBeUnits => {
            check_allowed_params(asset, &["unit_size", "source_width", "clamp_output"])?;
            lzss_be_units_params(asset)?;
        }
        Codec::LzRlePat => {
            check_allowed_params(asset, &["decoded_length"])?;
            lz_rle_pat_params(asset)?;
        }
        Codec::LzssBandaiG => {
            check_allowed_params(asset, &["planes", "header_bytes"])?;
            lzss_bandai_g_params(asset)?;
        }
        Codec::HuffmanStatic => {
            check_allowed_params(
                asset,
                &["tree", "tree_offset", "tree_length", "decoded_length"],
            )?;
            huffman_static_params(asset)?;
        }
        Codec::RowdictRle => {
            check_allowed_params(
                asset,
                &["dict", "dict_offset", "dict_length", "decoded_length"],
            )?;
            dict_codec_params(asset, "ws-rowdict-rle", 4)?;
        }
        Codec::TiledictRle => {
            check_allowed_params(
                asset,
                &["dict", "dict_offset", "dict_length", "decoded_length"],
            )?;
            dict_codec_params(asset, "ws-tiledict-rle", 32)?;
        }
        Codec::HuffmanLsbTable256 => {
            check_allowed_params(asset, &["dict", "dict_offset", "dict_length"])?;
            huffman_lsb_table256_params(asset)?;
        }
        Codec::WordRle00 => {
            check_allowed_params(asset, &["decoded_length"])?;
            word_rle_00_params(asset)?;
        }
        Codec::StridedRle => {
            check_allowed_params(asset, &["planes"])?;
            strided_rle_params(asset)?;
        }
        Codec::Lz44 | Codec::LzssRing16 => {
            check_allowed_params(asset, &["decoded_length"])?;
            lz44_params(asset)?;
        }
        Codec::Rle2DoubleByte => {
            check_allowed_params(asset, &["planes"])?;
            rle2_double_byte_params(asset)?;
        }
        Codec::Lzs2 => {
            check_allowed_params(asset, &[])?;
        }
        _ => {
            check_allowed_params(asset, &[])?;
        }
    }
    codec_container_framing_lens(asset)?;
    Ok(())
}

fn okumura_params(asset: &Asset) -> Result<(usize, BitOrder, u8)> {
    let p = &asset.codec_params;
    let length = p
        .decoded_length
        .ok_or_else(|| malformed(format!("{}: okumura needs decoded_length", asset.id)))?
        .usize()?;
    let order = match p.bit_order.as_deref().unwrap_or("lsb") {
        "lsb" => BitOrder::LsbFirst,
        "msb" => BitOrder::MsbFirst,
        other => return Err(malformed(format!("{}: bit order {other:?}", asset.id))),
    };
    let fill = p.ring_fill.map_or(Ok(0x20), |n| {
        u8::try_from(n.0).map_err(|_| malformed("ring fill must be a byte"))
    })?;
    Ok((length, order, fill))
}

/// Decode the stored bytes at `offset`. With no declared length the codec's
/// terminator (or the text map's end control) defines the extent.
pub fn decode_asset(map: &AssetMap, charmaps: &Charmaps, rom: &[u8], id: &str) -> Result<Stored> {
    decode_asset_with_framing(map, charmaps, rom, id).map(|(stored, _)| stored)
}

/// Decode the stored bytes at `offset`, also returning any fixed-size container
/// framing (`codec_params.header_bytes` / `codec_params.trailer_bytes`) and
/// decoded framing (`format.header_bytes` / `format.trailer_bytes`) stripped
/// so replacement can re-attach them verbatim.
pub(crate) fn decode_asset_with_framing(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
) -> Result<(Stored, AssetFraming)> {
    let asset = map.asset(id)?;
    let offset = asset.offset.usize()?;
    if offset >= rom.len() {
        return Err(malformed(format!("{id}: offset beyond ROM")));
    }
    let declared = asset.length.map(|n| n.usize()).transpose()?;
    let full_window = match declared {
        Some(n) => bytes_at(rom, offset, n)?,
        None => &rom[offset..],
    };
    let (codec_head, codec_tail) = codec_container_framing_lens(asset)?;
    let total_codec_framing = codec_head + codec_tail;
    if full_window.len() < total_codec_framing {
        if codec_head > 0 && codec_tail > 0 {
            return Err(malformed(format!(
                "{id}: stored window ({} bytes) shorter than codec_params.header_bytes ({codec_head}) + codec_params.trailer_bytes ({codec_tail})",
                full_window.len()
            )));
        } else if codec_head > 0 {
            return Err(malformed(format!(
                "{id}: stored window ({} bytes) shorter than codec_params.header_bytes ({codec_head})",
                full_window.len()
            )));
        } else {
            return Err(malformed(format!(
                "{id}: stored window ({} bytes) shorter than codec_params.trailer_bytes ({codec_tail})",
                full_window.len()
            )));
        }
    }
    let codec_header = full_window[..codec_head].to_vec();
    let window = &full_window[codec_head..full_window.len() - codec_tail];
    let codec_offset = offset
        .checked_add(codec_head)
        .ok_or_else(|| malformed(format!("{id}: offset + codec_params.header_bytes overflow")))?;
    let mut codec_tag = None;
    let mut codec_table = None;
    let (length, codec_trailer, decoded) = 'decode: {
        let outcome = match asset.codec {
            Codec::Raw => {
                let pair = match declared {
                    Some(n) => (n, Vec::new(), window.to_vec()),
                    None if asset.kind == Kind::Text => {
                        let consumed = charmaps.terminated_length(asset, window)?;
                        (consumed, Vec::new(), window[..consumed].to_vec())
                    }
                    None => return Err(malformed(format!("{id}: raw asset needs a length"))),
                };
                break 'decode pair;
            }
            Codec::Okumura => {
                let (size, order, fill) = okumura_params(asset)?;
                let outcome = okumura::decode(window, size, order, fill, MAX_ASSET_BYTES)?;
                let total_consumed = codec_head + outcome.consumed + codec_tail;
                let (len, tail) = if let Some(n) = declared {
                    (n, full_window[full_window.len() - codec_tail..].to_vec())
                } else {
                    let tail_start = codec_head + outcome.consumed;
                    (
                        total_consumed,
                        full_window[tail_start..tail_start + codec_tail].to_vec(),
                    )
                };
                break 'decode (len, tail, outcome.bytes);
            }
            Codec::Lzs2 => lzs2::decode(window, MAX_DECODED)?,
            Codec::LzRle7f => lz_rle_7f::decode(window, MAX_DECODED)?,
            Codec::LzBits16 => lz_bits_16::decode(window, MAX_DECODED)?,
            Codec::LzU8Zero => lz_u8_zero::decode(window, MAX_DECODED)?,
            Codec::LzWord16Msb => lz_word16_msb::decode(window, MAX_DECODED)?,
            Codec::LzWordCounted => lz_word_counted::decode_at(window, MAX_DECODED, codec_offset)?,
            Codec::LzssU16Zero => {
                let (destination, policy) = lzss_u16_params(asset)?;
                lzss_u16_zero::decode_with_policy(window, MAX_ASSET_BYTES, destination, policy)?
            }
            Codec::Lzss12 => {
                let (size, history) = lzss12_params(asset)?;
                lzss_12::decode_with_history(window, history, size, MAX_ASSET_BYTES)?
            }
            Codec::Lzss12Ext => {
                let (size, history) = lzss12_ext_params(asset)?;
                lzss_12_ext::decode_with_history(window, history, size, MAX_ASSET_BYTES)?
            }
            Codec::LzssBeUnits => {
                let (unit_size, source_width, clamp_output) = lzss_be_units_params(asset)?;
                lzss_be_units::decode_with_clamp(
                    window,
                    unit_size,
                    source_width,
                    clamp_output,
                    MAX_DECODED,
                )?
            }
            Codec::Rle77ee => rle_77ee::decode(window, MAX_ASSET_BYTES)?,
            Codec::RlePcm00 => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-rle-pcm-00 asset needs a length"
                    )));
                }
                rle_pcm_00::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::CountedWordLz => counted_word_lz::decode(window, MAX_DECODED)?,
            Codec::Dpcm6bit => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-dpcm-6bit asset needs a length"
                    )));
                }
                dpcm_6bit::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::Lzss11_5 => lzss_11_5::decode(window, MAX_DECODED)?,
            Codec::Flag16Distance11 => flag16_distance11::decode(window, MAX_DECODED)?,
            Codec::PlanarRle => {
                let outcome = planar_rle::decode(window, MAX_DECODED)?;
                codec_tag = Some(u16::from_le_bytes([window[0], window[1]]));
                outcome
            }
            Codec::LzssTokenBe => {
                let outcome = lzss_token_be::decode(window, MAX_DECODED)?;
                codec_tag = Some(u16::from(window[0]));
                outcome
            }
            Codec::NibbleLzssRing8 => nibble_lzss_ring8::decode(window, MAX_DECODED)?,
            Codec::ByteLzssRing8 => byte_lzss_ring8::decode(window, MAX_DECODED)?,
            Codec::ZeroRle16 => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-zero-rle16 asset needs a length"
                    )));
                }
                zero_rle16::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::LzTile7b => lz_tile_7b::decode(window, MAX_DECODED)?,
            Codec::LzCommand16Lsb => {
                let history = lz_command16_lsb_params(asset)?;
                lz_command16_lsb::decode_with_history(window, history, MAX_DECODED)?
            }
            Codec::LzssMsbDistance12 => {
                let (size, history) = lzss12_ext_params(asset)?;
                lzss_msb_distance12::decode_with_history(window, history, size, MAX_ASSET_BYTES)?
            }
            Codec::Mask16Fill => mask16_fill::decode(window, MAX_DECODED)?,
            Codec::Dpcm4bitNibble => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-dpcm-4bit-nibble asset needs a length"
                    )));
                }
                dpcm_4bit_nibble::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::LzRlePat => {
                let size = lz_rle_pat_params(asset)?;
                lz_rle_pat::decode(window, size, MAX_DECODED)?
            }
            Codec::LzssBandaiG => {
                let (planes, _header_bytes) = lzss_bandai_g_params(asset)?;
                if planes == 2 {
                    lzss_bandai_g::decode_2plane(window, 0, MAX_DECODED)?
                } else {
                    lzss_bandai_g::decode(window, MAX_DECODED)?
                }
            }
            Codec::Rle16Bit15 => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-rle16-bit15 asset needs a length"
                    )));
                }
                rle16_bit15::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::TileXorPack => tile_xor_pack::decode(window, MAX_DECODED)?,
            Codec::Lzss11_5Direct => {
                let outcome = lzss_11_5_direct::decode(window, MAX_DECODED)?;
                codec_tag = Some(u16::from_le_bytes([window[2], window[3]]));
                outcome
            }
            Codec::HuffmanStatic => {
                let (tree_offset, tree_length, decoded_length) = huffman_static_params(asset)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-huffman-static asset needs a length or decoded_length"
                    )));
                }
                let tree_slice: &[u8] = if let Some(ref tree) = asset.codec_params.tree {
                    tree.as_slice()
                } else {
                    let off = tree_offset.ok_or_else(|| {
                        malformed(format!(
                            "{id}: ws-huffman-static requires tree or tree_offset"
                        ))
                    })?;
                    let len = tree_length.unwrap_or(1024);
                    if off.checked_add(2).is_none_or(|min_end| min_end > rom.len()) {
                        return Err(malformed(format!(
                            "{id}: ws-huffman-static tree_offset out of ROM bounds"
                        )));
                    }
                    let end = off.saturating_add(len).min(rom.len());
                    rom.get(off..end).ok_or_else(|| {
                        malformed(format!(
                            "{id}: ws-huffman-static tree_offset out of ROM bounds"
                        ))
                    })?
                };
                codec_table = Some(tree_slice.to_vec());
                huffman_static::decode(window, tree_slice, decoded_length, MAX_DECODED)?
            }
            Codec::RleLz4Cmd => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-rle-lz4-cmd asset needs a length"
                    )));
                }
                rle_lz4_cmd::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::WordRle00 => {
                let decoded_length = word_rle_00_params(asset)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-word-rle-00 asset needs a length or decoded_length"
                    )));
                }
                word_rle_00::decode(window, decoded_length, MAX_ASSET_BYTES)?
            }
            Codec::Dpcm4bitSm => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-dpcm-4bit-sm asset needs a length"
                    )));
                }
                dpcm_4bit_sm::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::Wave4bitPacked => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-wave-4bit-packed asset needs a length"
                    )));
                }
                wave_4bit_packed::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::Tilemap2bit => tilemap_2bit::decode(window, MAX_DECODED)?,
            Codec::Lzss12_4Msb => lzss_12_4_msb::decode(window, MAX_DECODED)?,
            Codec::StridedRle => {
                let planes = strided_rle_params(asset)?;
                strided_rle::decode(window, planes, MAX_DECODED)?
            }
            Codec::Dict16Rle => dict16_rle::decode(window, MAX_DECODED)?,
            Codec::Lz44 => {
                let decoded_length = lz44_params(asset)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-lz44 asset needs a length or decoded_length"
                    )));
                }
                lz44::decode(window, decoded_length, MAX_DECODED)?
            }
            Codec::Rle2DoubleByte => {
                let planes = rle2_double_byte_params(asset)?;
                rle2_double_byte::decode(window, planes, MAX_DECODED)?
            }
            Codec::RleWord7b => {
                if declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-rle-word-7b asset needs a length"
                    )));
                }
                rle_word_7b::decode(window, MAX_ASSET_BYTES)?
            }
            Codec::WordRleFlag => word_rle_flag::decode(window, MAX_DECODED)?,
            Codec::LzssU8Neg12Zero => lzss_u8_neg12_zero::decode(window, MAX_DECODED)?,
            Codec::Lz77Var8Msb => lz77_var8_msb::decode(window, MAX_DECODED)?,
            Codec::LzBit8Msb => lz_bit8_msb::decode(window, MAX_DECODED)?,
            Codec::Lz16CmdNeg16 => lz16_cmd_neg16::decode(window, MAX_DECODED)?,
            Codec::LzCmd8D12Zero => lz_cmd8_d12_zero::decode(window, MAX_DECODED)?,
            Codec::NibbleEg1Rle => nibble_eg1_rle::decode(window, MAX_DECODED)?,
            Codec::Tile2x2Bits => tile_2x2_bits::decode(window, MAX_DECODED)?,
            Codec::MapPair24Rle => map_pair24_rle::decode(window, MAX_DECODED)?,
            Codec::MapWord16Rle => map_word16_rle::decode(window, MAX_DECODED)?,
            Codec::TilemapWordRle => tilemap_word_rle::decode(window, MAX_DECODED)?,
            Codec::Unary16LzRleInc => unary16_lz_rle_inc::decode(window, MAX_DECODED)?,
            Codec::NibbleWordRle => nibble_word_rle::decode(window, MAX_DECODED)?,
            Codec::MapRowRle => map_row_rle::decode(window, MAX_DECODED)?,
            Codec::RleBit7Ff => rle_bit7_ff::decode(window, MAX_DECODED)?,
            Codec::LzssTokenBeMsb11 => lzss_token_be_msb11::decode(window, MAX_DECODED)?,
            Codec::PlanarRleLen16 => planar_rle_len16::decode(window, MAX_DECODED)?,
            Codec::HuffmanLsbTable256 => {
                let (dict_offset, dict_length) = huffman_lsb_table256_params(asset)?;
                let dict_slice = resolve_dict_slice(
                    asset,
                    rom,
                    "ws-huffman-lsb-table256",
                    huffman_lsb_table256::TABLE_BYTES,
                    dict_offset,
                    Some(dict_length),
                )?;
                codec_table = Some(dict_slice.to_vec());
                huffman_lsb_table256::decode_with_dict(window, dict_slice, MAX_DECODED)?
            }
            Codec::RowdictRle => {
                let (dict_offset, dict_length, decoded_length) =
                    dict_codec_params(asset, "ws-rowdict-rle", 4)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-rowdict-rle asset needs a length or decoded_length"
                    )));
                }
                let dict_slice =
                    resolve_dict_slice(asset, rom, "ws-rowdict-rle", 4, dict_offset, dict_length)?;
                codec_table = Some(dict_slice.to_vec());
                rowdict_rle::decode_with_dict(window, dict_slice, decoded_length, MAX_DECODED)?
            }
            Codec::TiledictRle => {
                let (dict_offset, dict_length, decoded_length) =
                    dict_codec_params(asset, "ws-tiledict-rle", 32)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-tiledict-rle asset needs a length or decoded_length"
                    )));
                }
                let dict_slice = resolve_dict_slice(
                    asset,
                    rom,
                    "ws-tiledict-rle",
                    32,
                    dict_offset,
                    dict_length,
                )?;
                codec_table = Some(dict_slice.to_vec());
                tiledict_rle::decode_with_dict(window, dict_slice, decoded_length, MAX_DECODED)?
            }
            Codec::LzssRing16 => {
                let decoded_length = lz44_params(asset)?;
                if decoded_length.is_none() && declared.is_none() {
                    return Err(malformed(format!(
                        "{id}: ws-lzss-ring16 asset needs a length or decoded_length"
                    )));
                }
                lzss_ring16::decode(window, decoded_length, MAX_DECODED)?
            }
        };
        let total_consumed = codec_head + outcome.consumed + codec_tail;
        if let Some(n) = declared {
            if total_consumed != n {
                return Err(malformed(format!(
                    "{id}: codec consumed {total_consumed} of {n} declared stored bytes",
                )));
            }
        }
        let tail_start = codec_head + outcome.consumed;
        let tail = full_window[tail_start..tail_start + codec_tail].to_vec();
        (total_consumed, tail, outcome.bytes)
    };
    if decoded.len() > MAX_ASSET_BYTES {
        return Err(malformed(format!("{id}: decoded asset too large")));
    }
    let (format_header, decoded, format_trailer) = strip_framing(asset, decoded)?;
    let decoded = strip_header(asset, decoded)?;
    allocation_capacity(asset, offset, length, rom.len())?;
    Ok((
        Stored {
            offset,
            length,
            decoded,
        },
        AssetFraming {
            codec_header,
            codec_trailer,
            format_header,
            format_trailer,
            codec_tag,
            codec_table,
        },
    ))
}

/// Validate explicit placement ownership without changing codec consumption.
pub(crate) fn allocation_capacity(
    asset: &Asset,
    offset: usize,
    length: usize,
    rom_len: usize,
) -> Result<usize> {
    let Some(capacity) = asset.reserved_capacity else {
        return Ok(length);
    };
    let capacity = capacity.usize()?;
    let end = offset
        .checked_add(capacity)
        .ok_or_else(|| malformed("reserved capacity overflow"))?;
    if capacity < length || capacity == 0 || end > rom_len.saturating_sub(ws_rom::FOOTER_SIZE) {
        return Err(malformed(format!(
            "{}: reserved capacity is smaller than stored length, empty, outside ROM or in footer",
            asset.id
        )));
    }
    Ok(capacity)
}

fn validate_reservation_ranges(
    map: &AssetMap,
    ranges: &[(&Asset, usize, usize, usize)],
) -> Result<()> {
    for (asset, start, stored_end, end) in ranges {
        if asset.reserved_capacity.is_none() {
            continue;
        }
        for (other, other_start, _, other_end) in ranges {
            if stored_end < end
                && asset.id != other.id
                && stored_end < other_end
                && other_start < end
            {
                return Err(malformed(format!(
                    "{}: reserved tail overlaps asset {}",
                    asset.id, other.id
                )));
            }
        }
        for free in &map.free_space {
            let fs = free.offset.usize()?;
            let fe = fs
                .checked_add(free.length.usize()?)
                .ok_or_else(|| malformed("free range overflow"))?;
            if fs < *end && *start < fe {
                return Err(malformed(format!(
                    "{}: reserved capacity overlaps free space",
                    asset.id
                )));
            }
        }
    }
    Ok(())
}

/// Additional reserved bytes cannot share ownership, even when stored aliases
/// are explicitly allowed to overlap. Old maps retain their existing policy.
pub(crate) fn validate_reservations(map: &AssetMap, charmaps: &Charmaps, rom: &[u8]) -> Result<()> {
    if !map.assets.iter().any(|a| a.reserved_capacity.is_some()) {
        return Ok(());
    }
    let mut ranges = Vec::with_capacity(map.assets.len());
    for asset in &map.assets {
        let stored = decode_asset(map, charmaps, rom, &asset.id)?;
        let capacity = allocation_capacity(asset, stored.offset, stored.length, rom.len())?;
        ranges.push((
            asset,
            stored.offset,
            stored.offset + stored.length,
            stored.offset + capacity,
        ));
    }
    validate_reservation_ranges(map, &ranges)
}

/// Validate reservations using already-decoded asset results, avoiding redundant decodes.
pub(crate) fn validate_reservations_with_decoded(
    map: &AssetMap,
    decoded: &[Result<Stored>],
    rom_len: usize,
) -> Result<()> {
    if !map.assets.iter().any(|a| a.reserved_capacity.is_some()) {
        return Ok(());
    }
    let mut ranges = Vec::with_capacity(map.assets.len());
    for (asset, res) in map.assets.iter().zip(decoded) {
        let stored = match res {
            Ok(s) => s,
            Err(e) => return Err(malformed(e.to_string())),
        };
        let capacity = allocation_capacity(asset, stored.offset, stored.length, rom_len)?;
        ranges.push((
            asset,
            stored.offset,
            stored.offset + stored.length,
            stored.offset + capacity,
        ));
    }
    validate_reservation_ranges(map, &ranges)
}

/// Stored range without keeping the payload.
pub fn stored_range(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    id: &str,
) -> Result<(usize, usize)> {
    let s = decode_asset(map, charmaps, rom, id)?;
    Ok((s.offset, s.length))
}

fn u16_at(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

/// Bytes per payload unit counted by a typed inline header.
fn header_unit(asset: &Asset) -> Result<usize> {
    match asset.format.header.as_deref() {
        Some("u16-count" | "u16-tile-count") if asset.kind == Kind::Tiles => {
            Ok(crate::gfx::tile_format(asset)?.bytes_per_tile())
        }
        Some("u16-word-count") => Ok(2),
        Some("u16-byte-length") => Ok(1),
        Some("u16-width-height" | "u8-width-height") if asset.kind == Kind::Tilemap => {
            Ok(if asset.format.entry.as_deref() == Some("byte") {
                1
            } else {
                2
            })
        }
        Some(other) => Err(malformed(format!(
            "{}: header {other:?} does not apply to a {} asset",
            asset.id,
            asset.kind.name()
        ))),
        None => Ok(0),
    }
}

/// Strip fixed-size leading header (`format.header_bytes`) and trailing footer
/// (`format.trailer_bytes`) from the decoded stream.
fn strip_framing(asset: &Asset, mut bytes: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let head_len = match asset.format.header_bytes {
        Some(n) => n.usize()?,
        None => 0,
    };
    let tail_len = match asset.format.trailer_bytes {
        Some(n) => n.usize()?,
        None => 0,
    };
    if head_len == 0 && tail_len == 0 {
        return Ok((Vec::new(), bytes, Vec::new()));
    }
    let total_framing = head_len.checked_add(tail_len).ok_or_else(|| {
        malformed(format!(
            "{}: header_bytes ({head_len}) + trailer_bytes ({tail_len}) overflow",
            asset.id
        ))
    })?;
    if bytes.len() < total_framing {
        if head_len > 0 && tail_len > 0 {
            return Err(malformed(format!(
                "{}: payload ({} bytes) shorter than header_bytes ({head_len}) + trailer_bytes ({tail_len})",
                asset.id,
                bytes.len()
            )));
        } else if head_len > 0 {
            return Err(malformed(format!(
                "{}: payload ({} bytes) shorter than header_bytes ({head_len})",
                asset.id,
                bytes.len()
            )));
        } else {
            return Err(malformed(format!(
                "{}: payload ({} bytes) shorter than trailer_bytes ({tail_len})",
                asset.id,
                bytes.len()
            )));
        }
    }
    let tail = if tail_len > 0 {
        bytes.split_off(bytes.len() - tail_len)
    } else {
        Vec::new()
    };
    let head = if head_len > 0 {
        let payload = bytes.split_off(head_len);
        std::mem::replace(&mut bytes, payload)
    } else {
        Vec::new()
    };
    Ok((head, bytes, tail))
}

/// Prepend a fixed-size leading header declared via `format.header_bytes`.
fn prepend_header_bytes(
    asset: &Asset,
    body: Vec<u8>,
    header_bytes: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let Some(declared) = asset.format.header_bytes else {
        return Ok(body);
    };
    let n = declared.usize()?;
    if n == 0 {
        return Ok(body);
    }
    let mut out = Vec::with_capacity(n + body.len());
    if let Some(h) = header_bytes {
        if h.len() != n {
            return Err(malformed(format!(
                "{}: header prefix length {} does not match header_bytes ({n})",
                asset.id,
                h.len()
            )));
        }
        out.extend_from_slice(h);
    } else {
        out.resize(n, 0);
    }
    out.extend_from_slice(&body);
    Ok(out)
}

/// Append a fixed-size trailing footer declared via `format.trailer_bytes`.
fn add_trailer(asset: &Asset, out: &mut Vec<u8>, trailer: Option<&[u8]>) -> Result<()> {
    let Some(declared) = asset.format.trailer_bytes else {
        return Ok(());
    };
    let n = declared.usize()?;
    if n == 0 {
        return Ok(());
    }
    if let Some(t) = trailer {
        if t.len() != n {
            return Err(malformed(format!(
                "{}: trailer length {} does not match trailer_bytes ({n})",
                asset.id,
                t.len()
            )));
        }
        out.extend_from_slice(t);
    } else {
        out.resize(out.len() + n, 0);
    }
    Ok(())
}

/// Check and remove the size header: the payload must be exactly what it counts.
fn strip_header(asset: &Asset, mut bytes: Vec<u8>) -> Result<Vec<u8>> {
    let unit = header_unit(asset)?;
    let Some(kind) = asset.format.header.as_deref() else {
        return Ok(bytes);
    };
    let (size, counted) = match kind {
        "u16-count" | "u16-tile-count" | "u16-word-count" | "u16-byte-length"
            if bytes.len() >= 2 =>
        {
            (2, u16_at(&bytes, 0))
        }
        "u8-width-height" if bytes.len() >= 2 => {
            let (w, h) = (usize::from(bytes[0]), usize::from(bytes[1]));
            let f = &asset.format;
            let declared = |n: Option<Num>| n.map(|n| n.usize()).transpose();
            if declared(f.width)?.is_some_and(|d| d != w)
                || declared(f.height)?.is_some_and(|d| d != h)
            {
                return Err(malformed(format!(
                    "{}: header says {w}x{h}, the map declares {:?}x{:?}",
                    asset.id, f.width, f.height
                )));
            }
            let total = w.checked_mul(h).ok_or_else(|| {
                malformed(format!("{}: header dimensions {w}x{h} overflow", asset.id))
            })?;
            (2, total)
        }
        "u16-width-height" if bytes.len() >= 4 => {
            let (w, h) = (u16_at(&bytes, 0), u16_at(&bytes, 2));
            let f = &asset.format;
            let declared = |n: Option<Num>| n.map(|n| n.usize()).transpose();
            if declared(f.width)?.is_some_and(|d| d != w)
                || declared(f.height)?.is_some_and(|d| d != h)
            {
                return Err(malformed(format!(
                    "{}: header says {w}x{h}, the map declares {:?}x{:?}",
                    asset.id, f.width, f.height
                )));
            }
            let total = w.checked_mul(h).ok_or_else(|| {
                malformed(format!("{}: header dimensions {w}x{h} overflow", asset.id))
            })?;
            (4, total)
        }
        _ => {
            return Err(malformed(format!(
                "{}: payload shorter than its header",
                asset.id
            )))
        }
    };
    let expected = counted.checked_mul(unit).ok_or_else(|| {
        malformed(format!(
            "{}: header counts {counted} units of {unit} bytes (overflow)",
            asset.id
        ))
    })?;
    if bytes.len() - size != expected {
        return Err(malformed(format!(
            "{}: header counts {counted} units of {unit} bytes but {} payload bytes follow",
            asset.id,
            bytes.len() - size
        )));
    }
    bytes.drain(..size);
    Ok(bytes)
}

/// Prefix a payload with its size header.
fn add_header(asset: &Asset, decoded: &[u8]) -> Result<Vec<u8>> {
    let unit = header_unit(asset)?;
    let header: Vec<u8> = match asset.format.header.as_deref() {
        None => return Ok(decoded.to_vec()),
        Some("u16-count" | "u16-tile-count") => {
            if !decoded.len().is_multiple_of(unit) {
                return Err(malformed(format!(
                    "{}: not a whole number of tiles",
                    asset.id
                )));
            }
            let count = u16::try_from(decoded.len() / unit)
                .map_err(|_| malformed(format!("{}: tile count exceeds 16 bits", asset.id)))?;
            count.to_le_bytes().to_vec()
        }
        Some("u16-word-count") => {
            if !decoded.len().is_multiple_of(unit) {
                return Err(malformed(format!(
                    "{}: not a whole number of 16-bit words",
                    asset.id
                )));
            }
            let count = u16::try_from(decoded.len() / unit)
                .map_err(|_| malformed(format!("{}: word count exceeds 16 bits", asset.id)))?;
            count.to_le_bytes().to_vec()
        }
        Some("u16-byte-length") => {
            let count = u16::try_from(decoded.len())
                .map_err(|_| malformed(format!("{}: byte length exceeds 16 bits", asset.id)))?;
            count.to_le_bytes().to_vec()
        }
        Some("u8-width-height") => {
            let f = &asset.format;
            let w = f
                .width
                .ok_or_else(|| malformed(format!("{}: tilemap width", asset.id)))?
                .usize()?;
            let h = f
                .height
                .ok_or_else(|| malformed(format!("{}: tilemap height", asset.id)))?
                .usize()?;
            let dim =
                |n: usize| u8::try_from(n).map_err(|_| malformed("map dimension exceeds 8 bits"));
            let w8 = dim(w)?;
            let h8 = dim(h)?;
            let expected = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(unit))
                .ok_or_else(|| {
                    malformed(format!("{}: map dimensions {w}x{h} overflow", asset.id))
                })?;
            if decoded.len() != expected {
                return Err(malformed(format!(
                    "{}: a {w}x{h} map needs {expected} payload bytes",
                    asset.id
                )));
            }
            vec![w8, h8]
        }
        Some(_) => {
            let f = &asset.format;
            let w = f
                .width
                .ok_or_else(|| malformed(format!("{}: tilemap width", asset.id)))?
                .usize()?;
            let h = f
                .height
                .ok_or_else(|| malformed(format!("{}: tilemap height", asset.id)))?
                .usize()?;
            let dim =
                |n: usize| u16::try_from(n).map_err(|_| malformed("map dimension exceeds 16 bits"));
            let w16 = dim(w)?;
            let h16 = dim(h)?;
            let expected = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(unit))
                .ok_or_else(|| {
                    malformed(format!("{}: map dimensions {w}x{h} overflow", asset.id))
                })?;
            if decoded.len() != expected {
                return Err(malformed(format!(
                    "{}: a {w}x{h} map needs {expected} payload bytes",
                    asset.id
                )));
            }
            [w16.to_le_bytes(), h16.to_le_bytes()].concat()
        }
    };
    Ok([header, decoded.to_vec()].concat())
}

fn planar_rle_geometry(asset: &Asset, decoded_len: usize) -> Result<(u8, u8, u8)> {
    let bpp = asset.format.bpp.unwrap_or(4);
    if bpp != 2 && bpp != 4 {
        return Err(malformed(format!(
            "{}: ws-planar-rle encode requires format.bpp of 2 or 4 (got {bpp})",
            asset.id
        )));
    }
    let tile_bytes = usize::from(bpp) * 8;
    if decoded_len == 0 || !decoded_len.is_multiple_of(tile_bytes) {
        return Err(malformed(format!(
            "{}: ws-planar-rle payload length {decoded_len} is not a positive multiple of {tile_bytes}",
            asset.id
        )));
    }
    let total_tiles = decoded_len / tile_bytes;
    match (asset.format.width, asset.format.height) {
        (Some(w), Some(h)) => {
            let w = u8::try_from(w.0).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle width_tiles out of range",
                    asset.id
                ))
            })?;
            let h = u8::try_from(h.0).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle height_tiles out of range",
                    asset.id
                ))
            })?;
            Ok((w, h, bpp))
        }
        (Some(w), None) => {
            let w_usize = w.usize()?;
            if w_usize == 0 || !total_tiles.is_multiple_of(w_usize) {
                return Err(malformed(format!(
                    "{}: ws-planar-rle tile count {total_tiles} not divisible by width {w_usize}",
                    asset.id
                )));
            }
            let w = u8::try_from(w_usize).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle width_tiles out of range",
                    asset.id
                ))
            })?;
            let h = u8::try_from(total_tiles / w_usize).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle height_tiles out of range",
                    asset.id
                ))
            })?;
            Ok((w, h, bpp))
        }
        (None, Some(h)) => {
            let h_usize = h.usize()?;
            if h_usize == 0 || !total_tiles.is_multiple_of(h_usize) {
                return Err(malformed(format!(
                    "{}: ws-planar-rle tile count {total_tiles} not divisible by height {h_usize}",
                    asset.id
                )));
            }
            let h = u8::try_from(h_usize).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle height_tiles out of range",
                    asset.id
                ))
            })?;
            let w = u8::try_from(total_tiles / h_usize).map_err(|_| {
                malformed(format!(
                    "{}: ws-planar-rle width_tiles out of range",
                    asset.id
                ))
            })?;
            Ok((w, h, bpp))
        }
        (None, None) => {
            if total_tiles <= 64 {
                return Ok((total_tiles as u8, 1, bpp));
            }
            for w in (1..=64).rev() {
                if total_tiles.is_multiple_of(w) && total_tiles / w <= 64 {
                    return Ok((w as u8, (total_tiles / w) as u8, bpp));
                }
            }
            Err(malformed(format!(
                "{}: ws-planar-rle tile count {total_tiles} cannot be factored into width_tiles x height_tiles (1..=64)",
                asset.id
            )))
        }
    }
}

fn audio_rate_code(asset: &Asset) -> Result<u8> {
    match asset.format.sample_rate {
        None => Ok(2),
        Some(12_000) => Ok(1),
        Some(6_000) => Ok(2),
        Some(4_000) => Ok(3),
        Some(3_000) => Ok(4),
        Some(rate) => Err(malformed(format!(
            "{}: unsupported sample_rate {rate} (expected 3000, 4000, 6000, or 12000)",
            asset.id
        ))),
    }
}

/// Wrap encoded codec bytes with outer container framing (`codec_params.header_bytes`
/// and `codec_params.trailer_bytes`), re-attaching original bytes verbatim when
/// provided or zero-padding in standalone `encode_payload`.
fn wrap_codec_container_framing(
    asset: &Asset,
    encoded: Vec<u8>,
    framing: Option<&AssetFraming>,
) -> Result<Vec<u8>> {
    let (head_len, tail_len) = codec_container_framing_lens(asset)?;
    if head_len == 0 && tail_len == 0 {
        return Ok(encoded);
    }
    let mut out = Vec::with_capacity(head_len + encoded.len() + tail_len);
    if head_len > 0 {
        if let Some(h) = framing
            .filter(|f| !f.codec_header.is_empty())
            .map(|f| f.codec_header.as_slice())
        {
            if h.len() != head_len {
                return Err(malformed(format!(
                    "{}: codec header prefix length {} does not match codec_params.header_bytes ({head_len})",
                    asset.id,
                    h.len()
                )));
            }
            out.extend_from_slice(h);
        } else {
            out.resize(head_len, 0);
        }
    }
    out.extend_from_slice(&encoded);
    if tail_len > 0 {
        if let Some(t) = framing
            .filter(|f| !f.codec_trailer.is_empty())
            .map(|f| f.codec_trailer.as_slice())
        {
            if t.len() != tail_len {
                return Err(malformed(format!(
                    "{}: codec trailer length {} does not match codec_params.trailer_bytes ({tail_len})",
                    asset.id,
                    t.len()
                )));
            }
            out.extend_from_slice(t);
        } else {
            out.resize(out.len() + tail_len, 0);
        }
    }
    Ok(out)
}

/// Encode a decoded payload (with its optional leading `header_bytes`, typed
/// size header, and trailing `trailer_bytes`, when declared) with the asset's
/// codec.
pub fn encode_payload(asset: &Asset, decoded: &[u8]) -> Result<Vec<u8>> {
    encode_payload_with_framing(asset, decoded, None)
}

/// Encode a decoded payload, re-attaching explicit decoded framing
/// (`format.header_bytes` / `format.trailer_bytes`) and outer container framing
/// (`codec_params.header_bytes` / `codec_params.trailer_bytes`) when provided,
/// or zero-padding them otherwise.
pub(crate) fn encode_payload_with_framing(
    asset: &Asset,
    decoded: &[u8],
    framing: Option<&AssetFraming>,
) -> Result<Vec<u8>> {
    let (codec_head, _) = codec_container_framing_lens(asset)?;
    let format_header = framing
        .filter(|f| !f.format_header.is_empty())
        .map(|f| f.format_header.as_slice());
    let format_trailer = framing
        .filter(|f| !f.format_trailer.is_empty())
        .map(|f| f.format_trailer.as_slice());
    let framed = add_header(asset, decoded)?;
    let mut framed = prepend_header_bytes(asset, framed, format_header)?;
    add_trailer(asset, &mut framed, format_trailer)?;
    let decoded = framed.as_slice();
    let encoded = match asset.codec {
        Codec::Raw => Ok(decoded.to_vec()),
        Codec::LzRle7f => lz_rle_7f::encode(decoded),
        Codec::Lzs2 => lzs2::encode(decoded),
        Codec::LzBits16 => lz_bits_16::encode(decoded),
        Codec::LzU8Zero => lz_u8_zero::encode(decoded),
        Codec::LzWord16Msb => lz_word16_msb::encode(decoded),
        Codec::LzWordCounted => {
            let codec_offset = asset
                .offset
                .usize()?
                .checked_add(codec_head)
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: offset + codec_params.header_bytes overflow",
                        asset.id
                    ))
                })?;
            lz_word_counted::encode_at(decoded, codec_offset)
        }
        Codec::LzssU16Zero => {
            lzss_u16_params(asset)?;
            lzss_u16_zero::encode(decoded)
        }
        Codec::Lzss12 => {
            let (size, _) = lzss12_params(asset)?;
            if decoded.len() != size {
                return Err(malformed(format!(
                    "{}: LZSS payload must stay {size} bytes (the length lives in the carrier)",
                    asset.id
                )));
            }
            lzss_12::encode(decoded)
        }
        Codec::Okumura => {
            let (size, order, fill) = okumura_params(asset)?;
            if decoded.len() != size {
                return Err(malformed(format!(
                    "{}: okumura payload must stay {size} bytes (the length lives in code)",
                    asset.id
                )));
            }
            Ok(okumura::encode(decoded, order, fill))
        }
        Codec::Rle77ee => rle_77ee::encode(decoded),
        Codec::RlePcm00 => rle_pcm_00::encode(decoded),
        Codec::CountedWordLz => counted_word_lz::encode(decoded),
        Codec::Dpcm6bit => dpcm_6bit::encode(decoded),
        Codec::Lzss11_5 => lzss_11_5::encode(decoded),
        Codec::Flag16Distance11 => flag16_distance11::encode(decoded),
        Codec::PlanarRle => {
            let (w, h, bpp) = planar_rle_geometry(asset, decoded.len())?;
            let flags = framing.and_then(|f| f.codec_tag).unwrap_or(0);
            planar_rle::encode(decoded, flags, w, h, bpp)
        }
        Codec::LzssTokenBe => {
            let flags = framing.and_then(|f| f.codec_tag).unwrap_or(0) as u8;
            lzss_token_be::encode_with_flags(decoded, flags)
        }
        Codec::LzssBeUnits => {
            let (unit_size, source_width, _) = lzss_be_units_params(asset)?;
            lzss_be_units::encode(decoded, unit_size, source_width)
        }
        Codec::Lzss12Ext => {
            let (size, _) = lzss12_ext_params(asset)?;
            if decoded.len() != size {
                return Err(malformed(format!(
                    "{}: ws-lzss-12-ext payload must stay {size} bytes (the length lives in the carrier)",
                    asset.id
                )));
            }
            lzss_12_ext::encode(decoded)
        }
        Codec::NibbleLzssRing8 => nibble_lzss_ring8::encode(decoded),
        Codec::ByteLzssRing8 => byte_lzss_ring8::encode(decoded),
        Codec::ZeroRle16 => zero_rle16::encode(decoded),
        Codec::LzTile7b => lz_tile_7b::encode(decoded),
        Codec::LzCommand16Lsb => {
            lz_command16_lsb_params(asset)?;
            lz_command16_lsb::encode(decoded)
        }
        Codec::LzssMsbDistance12 => {
            let (size, _) = lzss12_ext_params(asset)?;
            if decoded.len() != size {
                return Err(malformed(format!(
                    "{}: ws-lzss-msb-distance12 payload must stay {size} bytes (the length lives in the carrier)",
                    asset.id
                )));
            }
            lzss_msb_distance12::encode(decoded)
        }
        Codec::Mask16Fill => mask16_fill::encode(decoded),
        Codec::Dpcm4bitNibble => dpcm_4bit_nibble::encode(decoded),
        Codec::LzRlePat => {
            let size = lz_rle_pat_params(asset)?;
            if decoded.len() != size {
                return Err(malformed(format!(
                    "{}: ws-lz-rle-pat payload must stay {size} bytes",
                    asset.id
                )));
            }
            lz_rle_pat::encode(decoded)
        }
        Codec::LzssBandaiG => {
            let (planes, _header_bytes) = lzss_bandai_g_params(asset)?;
            if planes == 2 {
                lzss_bandai_g::encode_2plane(decoded)
            } else {
                lzss_bandai_g::encode(decoded)
            }
        }
        Codec::Rle16Bit15 => rle16_bit15::encode(decoded),
        Codec::TileXorPack => tile_xor_pack::encode(decoded),
        Codec::Lzss11_5Direct => {
            let tag = framing.and_then(|f| f.codec_tag).unwrap_or(0);
            lzss_11_5_direct::encode_with_tag(decoded, tag)
        }
        Codec::HuffmanStatic => {
            let (_, _, decoded_length) = huffman_static_params(asset)?;
            if let Some(size) = decoded_length {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-huffman-static payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            let tree = asset
                .codec_params
                .tree
                .as_deref()
                .or_else(|| framing.and_then(|f| f.codec_table.as_deref()))
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-huffman-static encode requires inline codec_params.tree",
                        asset.id
                    ))
                })?;
            huffman_static::encode(decoded, tree)
        }
        Codec::RleLz4Cmd => rle_lz4_cmd::encode(decoded),
        Codec::WordRle00 => {
            if let Some(size) = word_rle_00_params(asset)? {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-word-rle-00 payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            word_rle_00::encode(decoded)
        }
        Codec::Dpcm4bitSm => {
            let rate_code = audio_rate_code(asset)?;
            dpcm_4bit_sm::encode_with_params(decoded, rate_code, 3)
        }
        Codec::Wave4bitPacked => {
            let rate_code = audio_rate_code(asset)?;
            wave_4bit_packed::encode_with_rate(decoded, rate_code)
        }
        Codec::Tilemap2bit => {
            let width = asset
                .format
                .width
                .and_then(|n| u8::try_from(n.0).ok())
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-tilemap-2bit encode requires format.width (1..=64)",
                        asset.id
                    ))
                })?;
            let height = asset
                .format
                .height
                .and_then(|n| u8::try_from(n.0).ok())
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-tilemap-2bit encode requires format.height (1..=64)",
                        asset.id
                    ))
                })?;
            tilemap_2bit::encode(width, height, decoded)
        }
        Codec::Lzss12_4Msb => lzss_12_4_msb::encode(decoded),
        Codec::StridedRle => {
            let planes = strided_rle_params(asset)?;
            strided_rle::encode(decoded, planes)
        }
        Codec::Dict16Rle => dict16_rle::encode(decoded),
        Codec::Lz44 => {
            if let Some(size) = lz44_params(asset)? {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-lz44 payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            lz44::encode(decoded)
        }
        Codec::Rle2DoubleByte => {
            let planes = rle2_double_byte_params(asset)?;
            rle2_double_byte::encode(decoded, planes)
        }
        Codec::RleWord7b => rle_word_7b::encode(decoded),
        Codec::WordRleFlag => word_rle_flag::encode(decoded),
        Codec::LzssU8Neg12Zero => lzss_u8_neg12_zero::encode(decoded),
        Codec::Lz77Var8Msb => lz77_var8_msb::encode(decoded),
        Codec::LzBit8Msb => lz_bit8_msb::encode(decoded),
        Codec::Lz16CmdNeg16 => lz16_cmd_neg16::encode(decoded),
        Codec::LzCmd8D12Zero => lz_cmd8_d12_zero::encode(decoded),
        Codec::NibbleEg1Rle => nibble_eg1_rle::encode(decoded),
        Codec::Tile2x2Bits => tile_2x2_bits::encode(decoded),
        Codec::MapPair24Rle => map_pair24_rle::encode(decoded),
        Codec::MapWord16Rle => map_word16_rle::encode(decoded),
        Codec::TilemapWordRle => tilemap_word_rle::encode(decoded),
        Codec::Unary16LzRleInc => unary16_lz_rle_inc::encode(decoded),
        Codec::NibbleWordRle => nibble_word_rle::encode(decoded),
        Codec::MapRowRle => map_row_rle::encode(decoded),
        Codec::RleBit7Ff => rle_bit7_ff::encode(decoded),
        Codec::LzssTokenBeMsb11 => lzss_token_be_msb11::encode(decoded),
        Codec::PlanarRleLen16 => planar_rle_len16::encode(decoded),
        Codec::HuffmanLsbTable256 => {
            huffman_lsb_table256_params(asset)?;
            let dict = asset
                .codec_params
                .dict
                .as_deref()
                .or_else(|| framing.and_then(|f| f.codec_table.as_deref()))
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-huffman-lsb-table256 encode requires inline codec_params.dict",
                        asset.id
                    ))
                })?;
            huffman_lsb_table256::encode_with_dict(decoded, dict)
        }
        Codec::RowdictRle => {
            let (_, _, decoded_length) = dict_codec_params(asset, "ws-rowdict-rle", 4)?;
            if let Some(size) = decoded_length {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-rowdict-rle payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            let dict = asset
                .codec_params
                .dict
                .as_deref()
                .or_else(|| framing.and_then(|f| f.codec_table.as_deref()))
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-rowdict-rle encode requires inline codec_params.dict",
                        asset.id
                    ))
                })?;
            rowdict_rle::encode_with_dict(decoded, dict)
        }
        Codec::TiledictRle => {
            let (_, _, decoded_length) = dict_codec_params(asset, "ws-tiledict-rle", 32)?;
            if let Some(size) = decoded_length {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-tiledict-rle payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            let dict = asset
                .codec_params
                .dict
                .as_deref()
                .or_else(|| framing.and_then(|f| f.codec_table.as_deref()))
                .ok_or_else(|| {
                    malformed(format!(
                        "{}: ws-tiledict-rle encode requires inline codec_params.dict",
                        asset.id
                    ))
                })?;
            tiledict_rle::encode_with_dict(decoded, dict)
        }
        Codec::LzssRing16 => {
            if let Some(size) = lz44_params(asset)? {
                if decoded.len() != size {
                    return Err(malformed(format!(
                        "{}: ws-lzss-ring16 payload must stay {size} bytes",
                        asset.id
                    )));
                }
            }
            lzss_ring16::encode(decoded)
        }
    }?;
    wrap_codec_container_framing(asset, encoded, framing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256_hex;

    #[test]
    fn huffman_static_rejects_overflowing_tree_offset() {
        let rom = vec![0u8; 16];
        let sha = sha256_hex(&rom);
        for bad_offset in [u64::MAX, 0xFFFF_FFFFu64] {
            let doc = serde_json::json!({
                "schema": crate::SCHEMA,
                "rom": { "size": rom.len(), "sha256": sha },
                "assets": [{
                    "id": "huff",
                    "kind": "other",
                    "offset": 0,
                    "length": 4,
                    "codec": "ws-huffman-static",
                    "codec_params": { "tree_offset": bad_offset }
                }]
            });
            let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
            let err = decode_asset(&map, &Charmaps::default(), &rom, "huff").unwrap_err();
            assert!(matches!(err, formatkit_core::Error::Malformed(_)));
        }
    }

    #[test]
    fn dict_codecs_reject_overflowing_dict_offset() {
        let rom = vec![0u8; 64];
        let sha = sha256_hex(&rom);
        for codec in ["ws-rowdict-rle", "ws-tiledict-rle"] {
            for bad_offset in [u64::MAX, 0xFFFF_FFFFu64] {
                let doc = serde_json::json!({
                    "schema": crate::SCHEMA,
                    "rom": { "size": rom.len(), "sha256": sha },
                    "assets": [{
                        "id": "d",
                        "kind": "other",
                        "offset": 0,
                        "length": 4,
                        "codec": codec,
                        "codec_params": { "dict_offset": bad_offset }
                    }]
                });
                let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
                let err = decode_asset(&map, &Charmaps::default(), &rom, "d").unwrap_err();
                assert!(matches!(err, formatkit_core::Error::Malformed(_)));
            }
        }
    }

    #[test]
    fn validate_codec_params_rejects_inapplicable_fields_and_accepts_valid() {
        let rom = vec![0u8; 16];
        let sha = sha256_hex(&rom);
        let parse = |codec: &str, params: serde_json::Value| {
            let doc = serde_json::json!({
                "schema": crate::SCHEMA,
                "rom": { "size": rom.len(), "sha256": sha },
                "assets": [{
                    "id": "a",
                    "kind": "other",
                    "offset": 0,
                    "length": 4,
                    "codec": codec,
                    "codec_params": params
                }]
            });
            AssetMap::from_json(doc.to_string().as_bytes())
        };

        // Valid Okumura params and generalized codec container framing remain accepted.
        assert!(parse(
            "ws-okumura-lzss",
            serde_json::json!({ "decoded_length": 16, "bit_order": "msb", "ring_fill": 0 })
        )
        .is_ok());
        assert!(parse(
            "ws-strided-rle",
            serde_json::json!({ "header_bytes": 2, "trailer_bytes": 2 })
        )
        .is_ok());
        assert!(parse(
            "ws-rle-77ee",
            serde_json::json!({ "header_bytes": 4, "trailer_bytes": 1 })
        )
        .is_ok());

        // Inapplicable fields on Okumura, Raw, Lzss12, and StridedRle are rejected.
        for (codec, params) in [
            (
                "ws-okumura-lzss",
                serde_json::json!({ "decoded_length": 16, "planes": 2 }),
            ),
            ("raw", serde_json::json!({ "ring_fill": 0 })),
            ("raw", serde_json::json!({ "header_bytes": 2 })),
            ("raw", serde_json::json!({ "trailer_bytes": 2 })),
            (
                "ws-lzss-12",
                serde_json::json!({ "decoded_length": 16, "history": [], "destination": 0 }),
            ),
            ("ws-strided-rle", serde_json::json!({ "ring_fill": 0 })),
            ("ws-rle-77ee", serde_json::json!({ "decoded_length": 16 })),
        ] {
            let err = parse(codec, params).unwrap_err();
            assert!(
                err.to_string().contains("not valid for this codec"),
                "unexpected error for {codec}: {err}"
            );
        }
    }

    #[test]
    fn format_trailer_bytes_strips_validates_renders_and_preserves_on_replace() {
        // Build a 2bpp planar tile stream (2 tiles = 32 B) plus a 2-byte trailing footer (0x34, 0x12).
        let mut tiles_plus_trailer: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(5)).collect();
        tiles_plus_trailer.extend_from_slice(&[0x34, 0x12]);
        let compressed = ws_compress::lz_word16_msb::encode(&tiles_plus_trailer).unwrap();

        let mut rom = vec![0u8; 256];
        rom[..compressed.len()].copy_from_slice(&compressed);
        let sha = sha256_hex(&rom);

        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "tiles_with_trailer",
                "kind": "tiles",
                "offset": 0,
                "length": compressed.len(),
                "codec": "ws-lz-word16-msb",
                "format": { "bpp": 2, "layout": "planar", "width": 2, "trailer_bytes": 2 }
            }]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let charmaps = Charmaps::default();

        // Decode strips the 2-byte trailer and captures it for replacement.
        let (stored, framing) =
            decode_asset_with_framing(&map, &charmaps, &rom, "tiles_with_trailer").unwrap();
        assert!(framing.format_header.is_empty());
        assert_eq!(stored.decoded.len(), 32);
        assert_eq!(stored.decoded, tiles_plus_trailer[..32]);
        assert_eq!(framing.format_trailer, vec![0x34, 0x12]);

        // Verification and tile rendering succeed because decoded.len() % 16 == 0.
        let report = crate::verify(&map, &charmaps, &rom).unwrap();
        assert!(report.ok(), "verify errors: {:?}", report.errors);

        // Encoding with explicit trailer re-appends the original trailing bytes verbatim.
        let asset = map.asset("tiles_with_trailer").unwrap();
        let new_tiles = vec![0xaa; 32];
        let reencoded = encode_payload_with_framing(asset, &new_tiles, Some(&framing)).unwrap();
        let raw_dec = ws_compress::lz_word16_msb::decode(&reencoded, MAX_DECODED).unwrap();
        assert_eq!(raw_dec.bytes.len(), 34);
        assert_eq!(&raw_dec.bytes[..32], &new_tiles[..]);
        assert_eq!(&raw_dec.bytes[32..], &[0x34, 0x12]);

        // Standalone encode_payload pads with zero trailer bytes and round-trips through decode_asset.
        let zero_reencoded = encode_payload(asset, &new_tiles).unwrap();
        let zero_raw = ws_compress::lz_word16_msb::decode(&zero_reencoded, MAX_DECODED).unwrap();
        assert_eq!(&zero_raw.bytes[32..], &[0x00, 0x00]);

        // Payload shorter than trailer_bytes is rejected cleanly.
        let mut short_rom = vec![0u8; 64];
        short_rom[0] = 0x55;
        let short_doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": short_rom.len(), "sha256": sha256_hex(&short_rom) },
            "assets": [{
                "id": "too_short",
                "kind": "tiles",
                "offset": 0,
                "length": 1,
                "codec": "raw",
                "format": { "bpp": 2, "layout": "planar", "trailer_bytes": 2 }
            }]
        });
        let short_map = AssetMap::from_json(short_doc.to_string().as_bytes()).unwrap();
        let short_cm = Charmaps::default();
        let err = decode_asset(&short_map, &short_cm, &short_rom, "too_short").unwrap_err();
        assert!(err.to_string().contains("shorter than trailer_bytes"));
    }

    #[test]
    fn format_header_bytes_and_trailer_bytes_bounds_and_framing() {
        let mut rom = vec![0u8; 64];
        rom[..3].copy_from_slice(&[0x11, 0x22, 0x33]);
        let sha = sha256_hex(&rom);
        let cm = Charmaps::default();

        // raw.len() < header_bytes
        let short_head = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "short_head",
                "kind": "tiles",
                "offset": 0,
                "length": 1,
                "codec": "raw",
                "format": { "bpp": 2, "layout": "planar", "header_bytes": 2 }
            }]
        });
        let map = AssetMap::from_json(short_head.to_string().as_bytes()).unwrap();
        let err = decode_asset(&map, &cm, &rom, "short_head").unwrap_err();
        assert!(
            err.to_string().contains("shorter than header_bytes"),
            "unexpected error: {err}"
        );

        // raw.len() (3) < header_bytes (2) + trailer_bytes (2)
        let short_both = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "short_both",
                "kind": "tiles",
                "offset": 0,
                "length": 3,
                "codec": "raw",
                "format": { "bpp": 2, "layout": "planar", "header_bytes": 2, "trailer_bytes": 2 }
            }]
        });
        let map_both = AssetMap::from_json(short_both.to_string().as_bytes()).unwrap();
        let err_both = decode_asset(&map_both, &cm, &rom, "short_both").unwrap_err();
        assert!(
            err_both
                .to_string()
                .contains("shorter than header_bytes (2) + trailer_bytes (2)"),
            "unexpected error: {err_both}"
        );

        // Standalone encode_payload zero-pads both header_bytes and trailer_bytes.
        let asset = map_both.asset("short_both").unwrap();
        let encoded = encode_payload(asset, &[0xAA, 0xBB]).unwrap();
        assert_eq!(encoded, vec![0x00, 0x00, 0xAA, 0xBB, 0x00, 0x00]);
    }

    #[test]
    fn codec_header_and_trailer_bytes_decode_bounds_and_replace_roundtrip() {
        // Compress 2 tiles (32 B) with ws-lz-word16-msb, wrapped in a 4-byte container
        // header [0xDE, 0xAD, 0xBE, 0xEF] and a 2-byte container trailer [0xCA, 0xFE].
        let orig_tiles: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(7)).collect();
        let compressed = ws_compress::lz_word16_msb::encode(&orig_tiles).unwrap();
        let container_header = [0xDEu8, 0xAD, 0xBE, 0xEF];
        let container_trailer = [0xCAu8, 0xFE];

        let mut stored_blob = Vec::new();
        stored_blob.extend_from_slice(&container_header);
        stored_blob.extend_from_slice(&compressed);
        stored_blob.extend_from_slice(&container_trailer);

        let mut rom = vec![0u8; 65536];
        rom[0x100..0x100 + stored_blob.len()].copy_from_slice(&stored_blob);
        crate::fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);

        // Test both explicit length and omitted length (self-delimited stream).
        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [
                {
                    "id": "tiles_framed_len",
                    "kind": "tiles",
                    "offset": 0x100,
                    "length": stored_blob.len(),
                    "codec": "ws-lz-word16-msb",
                    "codec_params": { "header_bytes": 4, "trailer_bytes": 2 },
                    "format": { "bpp": 2, "layout": "planar", "width": 2 }
                },
                {
                    "id": "tiles_framed_open",
                    "kind": "tiles",
                    "offset": 0x100,
                    "codec": "ws-lz-word16-msb",
                    "codec_params": { "header_bytes": 4, "trailer_bytes": 2 },
                    "format": { "bpp": 2, "layout": "planar", "width": 2 }
                }
            ]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let cm = Charmaps::default();

        for id in ["tiles_framed_len", "tiles_framed_open"] {
            let (stored, framing) = decode_asset_with_framing(&map, &cm, &rom, id).unwrap();
            assert_eq!(stored.offset, 0x100);
            assert_eq!(stored.length, stored_blob.len());
            assert_eq!(stored.decoded, orig_tiles);
            assert_eq!(framing.codec_header, container_header);
            assert_eq!(framing.codec_trailer, container_trailer);
            assert!(framing.format_header.is_empty());
            assert!(framing.format_trailer.is_empty());
        }

        // Standalone encode_payload zero-pads container header & trailer.
        let asset = map.asset("tiles_framed_len").unwrap();
        let new_tiles = vec![0x33u8; 32];
        let standalone = encode_payload(asset, &new_tiles).unwrap();
        let new_comp = ws_compress::lz_word16_msb::encode(&new_tiles).unwrap();
        assert_eq!(&standalone[..4], &[0, 0, 0, 0]);
        assert_eq!(&standalone[4..4 + new_comp.len()], new_comp.as_slice());
        assert_eq!(&standalone[4 + new_comp.len()..], &[0, 0]);

        // Full replace() round-trip preserves container header & trailer verbatim.
        let rep = crate::Replacement {
            id: "tiles_framed_len".into(),
            input: crate::ReplaceInput::Bytes(new_tiles.clone()),
        };
        let outcome = crate::replace(&map, &cm, &rom, &rep).unwrap();
        let (redecoded, reframing) =
            decode_asset_with_framing(&outcome.map, &cm, &outcome.rom, "tiles_framed_len").unwrap();
        assert_eq!(redecoded.decoded, new_tiles);
        assert_eq!(reframing.codec_header, container_header);
        assert_eq!(reframing.codec_trailer, container_trailer);
        assert_eq!(
            &outcome.rom[0x100..0x104],
            &container_header,
            "container header must be preserved verbatim in ROM"
        );
        let tail_at = 0x100 + redecoded.length - 2;
        assert_eq!(
            &outcome.rom[tail_at..tail_at + 2],
            &container_trailer,
            "container trailer must be preserved verbatim in ROM"
        );
    }

    #[test]
    fn codec_header_and_trailer_bytes_bounds_errors() {
        let mut rom = vec![0u8; 64];
        rom[..3].copy_from_slice(&[0x11, 0x22, 0x33]);
        let sha = sha256_hex(&rom);
        let cm = Charmaps::default();

        for (id, length, codec_params, expected_substr) in [
            (
                "short_head",
                2,
                serde_json::json!({ "header_bytes": 4 }),
                "shorter than codec_params.header_bytes (4)",
            ),
            (
                "short_tail",
                1,
                serde_json::json!({ "trailer_bytes": 2 }),
                "shorter than codec_params.trailer_bytes (2)",
            ),
            (
                "short_both",
                3,
                serde_json::json!({ "header_bytes": 2, "trailer_bytes": 2 }),
                "shorter than codec_params.header_bytes (2) + codec_params.trailer_bytes (2)",
            ),
        ] {
            let doc = serde_json::json!({
                "schema": crate::SCHEMA,
                "rom": { "size": rom.len(), "sha256": sha },
                "assets": [{
                    "id": id,
                    "kind": "other",
                    "offset": 0,
                    "length": length,
                    "codec": "ws-lz-word16-msb",
                    "codec_params": codec_params
                }]
            });
            let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
            let err = decode_asset(&map, &cm, &rom, id).unwrap_err();
            assert!(
                err.to_string().contains(expected_substr),
                "{id}: unexpected error: {err}"
            );
        }
    }

    #[test]
    fn lzss_11_5_direct_replace_preserves_stream_header_tag() {
        let orig_payload: Vec<u8> = (0..64u8).map(|i| (i / 4).wrapping_mul(11)).collect();
        let tag_bytes = [0x61u8, 0x73u8];
        let tag = u16::from_le_bytes(tag_bytes);
        let compressed =
            ws_compress::lzss_11_5_direct::encode_with_tag(&orig_payload, tag).unwrap();
        assert_eq!(&compressed[2..4], &tag_bytes);

        let mut rom = vec![0u8; 65536];
        let offset = 0x200usize;
        rom[offset..offset + compressed.len()].copy_from_slice(&compressed);
        crate::fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);

        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [{
                "id": "tagged_tiles",
                "kind": "tiles",
                "offset": offset,
                "length": compressed.len(),
                "codec": "ws-lzss-11-5-direct",
                "format": { "bpp": 2, "layout": "planar", "width": 4 }
            }]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let cm = Charmaps::default();

        let (stored, framing) = decode_asset_with_framing(&map, &cm, &rom, "tagged_tiles").unwrap();
        assert_eq!(stored.decoded, orig_payload);
        assert_eq!(framing.codec_tag, Some(tag));

        // Standalone encode_payload still defaults to a zero 2-byte header tag.
        let new_payload = vec![0x55u8; 64];
        let standalone = encode_payload(map.asset("tagged_tiles").unwrap(), &new_payload).unwrap();
        assert_eq!(&standalone[2..4], &[0x00, 0x00]);

        // Full replace() preserves the original 2-byte header tag in the ROM and decodes cleanly.
        let rep = crate::Replacement {
            id: "tagged_tiles".into(),
            input: crate::ReplaceInput::Bytes(new_payload.clone()),
        };
        let outcome = crate::replace(&map, &cm, &rom, &rep).unwrap();
        assert_eq!(
            &outcome.rom[offset + 2..offset + 4],
            &tag_bytes,
            "2-byte lzss-11-5-direct header tag must be preserved in replaced ROM"
        );
        let raw_dec =
            ws_compress::lzss_11_5_direct::decode(&outcome.rom[offset..], MAX_DECODED).unwrap();
        assert_eq!(raw_dec.bytes, new_payload);
        let (redecoded, reframing) =
            decode_asset_with_framing(&outcome.map, &cm, &outcome.rom, "tagged_tiles").unwrap();
        assert_eq!(redecoded.decoded, new_payload);
        assert_eq!(reframing.codec_tag, Some(tag));
    }

    #[test]
    fn sibling_stream_header_tags_preserved_on_replace() {
        let orig_tiles: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(5)).collect();
        let planar_flags = 0x1234u16;
        let planar_enc =
            ws_compress::planar_rle::encode(&orig_tiles, planar_flags, 2, 1, 2).unwrap();
        assert_eq!(&planar_enc[0..2], &planar_flags.to_le_bytes());

        let token_flags = 0x5Au8;
        let orig_blob: Vec<u8> = (0..64u8).map(|i| (i / 3).wrapping_mul(7)).collect();
        let token_enc =
            ws_compress::lzss_token_be::encode_with_flags(&orig_blob, token_flags).unwrap();
        assert_eq!(token_enc[0], token_flags);

        let mut rom = vec![0u8; 65536];
        let planar_off = 0x200usize;
        let token_off = 0x400usize;
        rom[planar_off..planar_off + planar_enc.len()].copy_from_slice(&planar_enc);
        rom[token_off..token_off + token_enc.len()].copy_from_slice(&token_enc);
        crate::fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);

        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [
                {
                    "id": "planar_tagged",
                    "kind": "tiles",
                    "offset": planar_off,
                    "length": planar_enc.len(),
                    "codec": "ws-planar-rle",
                    "format": { "bpp": 2, "layout": "planar", "width": 2, "height": 1 }
                },
                {
                    "id": "token_tagged",
                    "kind": "other",
                    "offset": token_off,
                    "length": token_enc.len(),
                    "codec": "ws-lzss-token-be"
                }
            ]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let cm = Charmaps::default();

        // Replace planar-rle asset and verify flags preserved.
        let new_tiles = vec![0xAAu8; 32];
        let standalone_planar =
            encode_payload(map.asset("planar_tagged").unwrap(), &new_tiles).unwrap();
        assert_eq!(&standalone_planar[0..2], &[0x00, 0x00]);
        let out_planar = crate::replace(
            &map,
            &cm,
            &rom,
            &crate::Replacement {
                id: "planar_tagged".into(),
                input: crate::ReplaceInput::Bytes(new_tiles.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            &out_planar.rom[planar_off..planar_off + 2],
            &planar_flags.to_le_bytes()
        );
        assert_eq!(
            decode_asset(&out_planar.map, &cm, &out_planar.rom, "planar_tagged")
                .unwrap()
                .decoded,
            new_tiles
        );

        // Replace lzss-token-be asset and verify flags byte preserved.
        let new_blob = vec![0x42u8; 64];
        let standalone_token =
            encode_payload(map.asset("token_tagged").unwrap(), &new_blob).unwrap();
        assert_eq!(standalone_token[0], 0x00);
        let out_token = crate::replace(
            &map,
            &cm,
            &rom,
            &crate::Replacement {
                id: "token_tagged".into(),
                input: crate::ReplaceInput::Bytes(new_blob.clone()),
            },
        )
        .unwrap();
        assert_eq!(out_token.rom[token_off], token_flags);
        assert_eq!(
            decode_asset(&out_token.map, &cm, &out_token.rom, "token_tagged")
                .unwrap()
                .decoded,
            new_blob
        );
    }

    #[test]
    fn formerly_decode_only_codecs_and_prefixed_2plane_bandai_g_round_trip_on_replace() {
        let orig_payload: Vec<u8> = (0..64u8).map(|i| (i / 4) ^ 0x55).collect();
        let new_payload: Vec<u8> = (0..64u8).map(|i| (i / 8).wrapping_mul(17)).collect();

        let enc_flag16 = flag16_distance11::encode(&orig_payload).unwrap();
        let enc_be_units = lzss_be_units::encode(&orig_payload, 16, 16).unwrap();
        let enc_12_ext = lzss_12_ext::encode(&orig_payload).unwrap();
        let enc_cmd16 = lz_command16_lsb::encode(&orig_payload).unwrap();
        let enc_msb12 = lzss_msb_distance12::encode(&orig_payload).unwrap();
        let enc_mask16 = mask16_fill::encode(&orig_payload).unwrap();
        let enc_lzs2 = lzs2::encode(&orig_payload).unwrap();
        let mut enc_bandai2 = vec![0xDE, 0xAD, 0xBE, 0xEF];
        enc_bandai2.extend_from_slice(&lzss_bandai_g::encode_2plane(&orig_payload).unwrap());

        let mut rom = vec![0xffu8; ws_rom::MIN_ROM_SIZE];
        let mut place = |bytes: &[u8], off: usize| {
            rom[off..off + bytes.len()].copy_from_slice(bytes);
            (off, bytes.len())
        };
        let (off_flag16, len_flag16) = place(&enc_flag16, 0x100);
        let (off_be_units, len_be_units) = place(&enc_be_units, 0x200);
        let (off_12_ext, len_12_ext) = place(&enc_12_ext, 0x300);
        let (off_cmd16, len_cmd16) = place(&enc_cmd16, 0x400);
        let (off_msb12, len_msb12) = place(&enc_msb12, 0x500);
        let (off_mask16, len_mask16) = place(&enc_mask16, 0x600);
        let (off_lzs2, len_lzs2) = place(&enc_lzs2, 0x700);
        let (off_bandai2, len_bandai2) = place(&enc_bandai2, 0x800);
        crate::fix_checksum(&mut rom).unwrap();
        let sha = sha256_hex(&rom);

        let doc = serde_json::json!({
            "schema": crate::SCHEMA,
            "rom": { "size": rom.len(), "sha256": sha },
            "assets": [
                {
                    "id": "a_flag16",
                    "kind": "other",
                    "offset": off_flag16,
                    "length": len_flag16,
                    "reserved_capacity": 128,
                    "codec": "ws-flag16-distance11"
                },
                {
                    "id": "a_be_units",
                    "kind": "other",
                    "offset": off_be_units,
                    "length": len_be_units,
                    "reserved_capacity": 128,
                    "codec": "ws-lzss-be-units",
                    "codec_params": { "unit_size": 16, "source_width": 16 }
                },
                {
                    "id": "a_12_ext",
                    "kind": "other",
                    "offset": off_12_ext,
                    "length": len_12_ext,
                    "reserved_capacity": 128,
                    "codec": "ws-lzss-12-ext",
                    "codec_params": { "decoded_length": 64 }
                },
                {
                    "id": "a_cmd16",
                    "kind": "other",
                    "offset": off_cmd16,
                    "length": len_cmd16,
                    "reserved_capacity": 128,
                    "codec": "ws-lz-command16-lsb"
                },
                {
                    "id": "a_msb12",
                    "kind": "other",
                    "offset": off_msb12,
                    "length": len_msb12,
                    "reserved_capacity": 128,
                    "codec": "ws-lzss-msb-distance12",
                    "codec_params": { "decoded_length": 64 }
                },
                {
                    "id": "a_mask16",
                    "kind": "other",
                    "offset": off_mask16,
                    "length": len_mask16,
                    "reserved_capacity": 128,
                    "codec": "ws-mask16-fill"
                },
                {
                    "id": "a_lzs2",
                    "kind": "other",
                    "offset": off_lzs2,
                    "length": len_lzs2,
                    "reserved_capacity": 128,
                    "codec": "ws-lzs2"
                },
                {
                    "id": "a_bandai2",
                    "kind": "other",
                    "offset": off_bandai2,
                    "length": len_bandai2,
                    "reserved_capacity": 128,
                    "codec": "ws-lzss-bandai-g",
                    "codec_params": { "planes": 2, "header_bytes": 4 }
                }
            ]
        });
        let map = AssetMap::from_json(doc.to_string().as_bytes()).unwrap();
        let cm = Charmaps::default();
        let ids = [
            "a_flag16",
            "a_be_units",
            "a_12_ext",
            "a_cmd16",
            "a_msb12",
            "a_mask16",
            "a_lzs2",
            "a_bandai2",
        ];
        for id in ids {
            assert_eq!(
                decode_asset(&map, &cm, &rom, id).unwrap().decoded,
                orig_payload,
                "initial decode mismatch for {id}"
            );
            let replaced = crate::replace(
                &map,
                &cm,
                &rom,
                &crate::Replacement {
                    id: id.into(),
                    input: crate::ReplaceInput::Bytes(new_payload.clone()),
                },
            )
            .unwrap();
            assert_eq!(
                decode_asset(&replaced.map, &cm, &replaced.rom, id)
                    .unwrap()
                    .decoded,
                new_payload,
                "replace round-trip mismatch for {id}"
            );
            if id == "a_bandai2" {
                assert_eq!(
                    &replaced.rom[off_bandai2..off_bandai2 + 4],
                    &[0xDE, 0xAD, 0xBE, 0xEF]
                );
            }
        }
    }
}
