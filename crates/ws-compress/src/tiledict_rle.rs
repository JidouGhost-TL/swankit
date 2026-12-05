//! 32-byte 4bpp tile dictionary RLE stream with repeat, incrementing, and
//! literal 14-bit tile-index commands.
//!
//! External dictionary addressing:
//! - A 14-bit tile index `idx` (`0..=0x3fff`) addresses a 32-byte tile at byte
//!   offset `idx * 32` inside the external dictionary slice.
//!
//! Stream layout:
//! - Sequence of 16-bit LE command words until `decoded_size` bytes are
//!   produced (when given) or the input slice is exhausted:
//!   - `word & 0x8000 != 0` (repeat run): read `cnt: u16_le` (`>= 1`), emit
//!     tile `word & 0x3fff` repeated `cnt` times.
//!   - `word & 0x4000 != 0` (increment run): read `cnt: u16_le` (`>= 1`), emit
//!     tiles `(word & 0x3fff + k) & 0x3fff` for `k` in `0..cnt`.
//!   - Otherwise (`word & 0xc000 == 0`, literal): emit tile `word & 0x3fff`.

use crate::{grow, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};
use std::collections::HashMap;

const TILE_BYTES: usize = 32;
const TILE_INDEX_MASK: u16 = 0x3fff;

fn lookup_tile(dict: &[u8], idx: u16) -> Result<&[u8]> {
    let off = usize::from(idx & TILE_INDEX_MASK) * TILE_BYTES;
    let end = off.checked_add(TILE_BYTES).ok_or(Error::InvalidField {
        what: "tiledict-rle dictionary tile out of bounds",
        value: off as u64,
    })?;
    dict.get(off..end).ok_or(Error::InvalidField {
        what: "tiledict-rle dictionary tile out of bounds",
        value: off as u64,
    })
}

/// Decode a `ws-tiledict-rle` stream against an external 32-byte tile dictionary.
///
/// When `decoded_size` is `Some(n)`, `n` must be a multiple of 32 and decoding stops
/// as soon as `n` bytes are produced, leaving any trailing carrier bytes unconsumed.
/// When `decoded_size` is `None`, tokens are decoded until `src` is exhausted.
pub fn decode(
    src: &[u8],
    dict: &[u8],
    decoded_size: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    if dict.len() < TILE_BYTES {
        return Err(Error::InvalidField {
            what: "tiledict-rle dictionary too short",
            value: dict.len() as u64,
        });
    }
    let limit = max_output.min(MAX_DECODED);
    if let Some(target) = decoded_size {
        if !target.is_multiple_of(TILE_BYTES) {
            return Err(Error::InvalidField {
                what: "tiledict-rle decoded_size must be a multiple of 32",
                value: target as u64,
            });
        }
        grow(&[], target, limit)?;
        if target == 0 {
            return Ok(DecodeOutcome {
                bytes: Vec::new(),
                consumed: 0,
            });
        }
    }

    let mut out = decoded_size.map_or_else(Vec::new, Vec::with_capacity);
    let mut r = Reader::new(src);

    loop {
        if let Some(target) = decoded_size {
            if out.len() == target {
                break;
            }
        } else if r.pos() == src.len() {
            break;
        }

        let word = r.u16_le()?;
        let idx = word & TILE_INDEX_MASK;

        if (word & 0x8000) != 0 {
            let cnt = usize::from(r.u16_le()?);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "tiledict-rle repeat run has zero count".into(),
                ));
            }
            let add_bytes = cnt.checked_mul(TILE_BYTES).ok_or(Error::ResourceLimit {
                resource: "decoded bytes",
                requested: u64::MAX,
                limit: limit as u64,
            })?;
            if decoded_size.is_some_and(|target| out.len().saturating_add(add_bytes) > target) {
                return Err(Error::Malformed(
                    "tiledict-rle repeat run exceeds decoded_size".into(),
                ));
            }
            grow(&out, add_bytes, limit)?;
            let tile = lookup_tile(dict, idx)?;
            for _ in 0..cnt {
                out.extend_from_slice(tile);
            }
        } else if (word & 0x4000) != 0 {
            let cnt = usize::from(r.u16_le()?);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "tiledict-rle increment run has zero count".into(),
                ));
            }
            let add_bytes = cnt.checked_mul(TILE_BYTES).ok_or(Error::ResourceLimit {
                resource: "decoded bytes",
                requested: u64::MAX,
                limit: limit as u64,
            })?;
            if decoded_size.is_some_and(|target| out.len().saturating_add(add_bytes) > target) {
                return Err(Error::Malformed(
                    "tiledict-rle increment run exceeds decoded_size".into(),
                ));
            }
            grow(&out, add_bytes, limit)?;
            let mut cur_idx = idx;
            for _ in 0..cnt {
                let tile = lookup_tile(dict, cur_idx)?;
                out.extend_from_slice(tile);
                cur_idx = cur_idx.wrapping_add(1) & TILE_INDEX_MASK;
            }
        } else {
            if decoded_size.is_some_and(|target| out.len() + TILE_BYTES > target) {
                return Err(Error::Malformed(
                    "tiledict-rle literal exceeds decoded_size".into(),
                ));
            }
            grow(&out, TILE_BYTES, limit)?;
            let tile = lookup_tile(dict, idx)?;
            out.extend_from_slice(tile);
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Alias for [`decode`] highlighting the external dictionary parameter.
pub fn decode_with_dict(
    src: &[u8],
    dict: &[u8],
    decoded_size: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode(src, dict, decoded_size, max_output)
}

/// Deterministic greedy encoder for `ws-tiledict-rle` against an external
/// 32-byte tile dictionary.
///
/// Every 32-byte tile in `decoded` must appear at a 32-byte aligned slot within
/// the first `0x4000 * 32` bytes of `dict`.
pub fn encode(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    if dict.len() < TILE_BYTES {
        return Err(Error::InvalidField {
            what: "tiledict-rle dictionary too short",
            value: dict.len() as u64,
        });
    }
    if !decoded.len().is_multiple_of(TILE_BYTES) {
        return Err(Error::InvalidField {
            what: "tiledict-rle input byte length must be a multiple of 32",
            value: decoded.len() as u64,
        });
    }
    if decoded.is_empty() {
        return Ok(Vec::new());
    }

    let dict_tiles = (dict.len() / TILE_BYTES).min(0x4000);
    let mut index: HashMap<[u8; TILE_BYTES], u16> = HashMap::with_capacity(dict_tiles);
    for slot in 0..dict_tiles {
        let off = slot * TILE_BYTES;
        let mut key = [0u8; TILE_BYTES];
        key.copy_from_slice(&dict[off..off + TILE_BYTES]);
        index.entry(key).or_insert(slot as u16);
    }

    let n_tiles = decoded.len() / TILE_BYTES;
    let mut indices: Vec<u16> = Vec::with_capacity(n_tiles);
    for (tile_i, chunk) in decoded.chunks_exact(TILE_BYTES).enumerate() {
        let mut key = [0u8; TILE_BYTES];
        key.copy_from_slice(chunk);
        let &idx = index.get(&key).ok_or(Error::InvalidField {
            what: "tiledict-rle tile missing from dictionary",
            value: tile_i as u64,
        })?;
        indices.push(idx);
    }

    Ok(encode_indices(&indices))
}

/// Alias for [`encode`] highlighting the external dictionary parameter.
pub fn encode_with_dict(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    encode(decoded, dict)
}

/// Encode an explicit sequence of 14-bit tile indices.
pub fn encode_indices(indices: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(indices.len() * 2);
    let n = indices.len();
    let mut i = 0usize;

    while i < n {
        let idx = indices[i] & TILE_INDEX_MASK;

        let mut rep = 1usize;
        while i + rep < n
            && rep < usize::from(u16::MAX)
            && (indices[i + rep] & TILE_INDEX_MASK) == idx
        {
            rep += 1;
        }

        let mut inc = 1usize;
        while i + inc < n
            && inc < usize::from(u16::MAX)
            && (indices[i + inc] & TILE_INDEX_MASK)
                == (idx.wrapping_add(inc as u16) & TILE_INDEX_MASK)
        {
            inc += 1;
        }

        if rep >= 2 && rep >= inc {
            out.extend_from_slice(&(idx | 0x8000).to_le_bytes());
            out.extend_from_slice(&(rep as u16).to_le_bytes());
            i += rep;
        } else if inc >= 2 {
            out.extend_from_slice(&(idx | 0x4000).to_le_bytes());
            out.extend_from_slice(&(inc as u16).to_le_bytes());
            i += inc;
        } else {
            out.extend_from_slice(&idx.to_le_bytes());
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dict(n_tiles: usize) -> Vec<u8> {
        let mut dict = vec![0u8; n_tiles * TILE_BYTES];
        for t in 0..n_tiles {
            for b in 0..TILE_BYTES {
                dict[t * TILE_BYTES + b] = ((t * 31 + b * 7 + 3) & 0xff) as u8;
            }
        }
        dict
    }

    #[test]
    fn roundtrip_literals_repeats_and_increments() {
        let dict = sample_dict(64);
        let indices = [0u16, 1, 2, 3, 4, 20, 20, 20, 7, 15, 16, 42];
        let mut raw = Vec::new();
        for &idx in &indices {
            let off = usize::from(idx) * TILE_BYTES;
            raw.extend_from_slice(&dict[off..off + TILE_BYTES]);
        }

        let enc = encode_with_dict(&raw, &dict).unwrap();
        let dec = decode_with_dict(&enc, &dict, Some(raw.len()), MAX_DECODED).unwrap();
        assert_eq!(dec.consumed, enc.len());
        assert_eq!(dec.bytes, raw);

        let dec_unsized = decode(&enc, &dict, None, MAX_DECODED).unwrap();
        assert_eq!(dec_unsized.consumed, enc.len());
        assert_eq!(dec_unsized.bytes, raw);
    }

    #[test]
    fn rejects_zero_counts_oob_and_bad_sizes() {
        let dict = sample_dict(4);
        // Zero repeat count
        assert!(decode(&[0x00, 0x80, 0x00, 0x00], &dict, None, MAX_DECODED).is_err());
        // Zero increment count
        assert!(decode(&[0x00, 0x40, 0x00, 0x00], &dict, None, MAX_DECODED).is_err());
        // OOB tile index
        assert!(decode(&[0x04, 0x00], &dict, None, MAX_DECODED).is_err());
        // Unaligned decoded_size
        assert!(decode(&[0x00, 0x00], &dict, Some(33), MAX_DECODED).is_err());
        // Overshooting decoded_size
        assert!(decode(&[0x00, 0x80, 0x03, 0x00], &dict, Some(64), MAX_DECODED).is_err());
    }
}
