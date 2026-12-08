//! 24-bit pair-RLE codec decoding to a fixed 16x16 (256 x `u16_le`) 10-bit
//! tile index grid (512 bytes).
//!
//! Stream layout:
//! - Leading byte `hdr: u8`:
//!   - `hdr == 0` (solid fill, 3 bytes total): read `w: u16_le`, emit 256
//!     copies of `w & 0x03ff` as `u16_le`.
//!   - `hdr > 0` (pair-RLE, `1 + 3 * (hdr + 1)` bytes total): read `hdr + 1`
//!     little-endian 24-bit tokens `u24 = b0 | (b1 << 8) | (b2 << 16)`:
//!     - `tile_odd = u24 & 0x03ff` (bits `0..=9`)
//!     - `tile_even = (u24 >> 10) & 0x03ff` (bits `10..=19`)
//!     - `pairs = (u24 >> 20) + 1` (bits `20..=23`, `1..=16` pairs = `2..=32` tiles)
//!     - Emit `(tile_even, tile_odd)` repeated `pairs` times as `u16_le`.
//! - Total decoded output is always exactly 256 tile indices (512 bytes).

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};

const TILE_COUNT: usize = 256;
const OUTPUT_BYTES: usize = TILE_COUNT * 2;
const TILE_MASK: u16 = 0x03ff;

/// Decode a `ws-map-pair24-rle` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    if OUTPUT_BYTES > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: OUTPUT_BYTES as u64,
            limit: limit as u64,
        });
    }

    let mut r = Reader::new(src);
    let hdr = r.u8()?;
    let mut out = Vec::with_capacity(OUTPUT_BYTES);

    if hdr == 0 {
        let tile = r.u16_le()? & TILE_MASK;
        let le = tile.to_le_bytes();
        for _ in 0..TILE_COUNT {
            out.extend_from_slice(&le);
        }
        return Ok(DecodeOutcome {
            bytes: out,
            consumed: r.pos(),
        });
    }

    let token_count = usize::from(hdr) + 1;
    let mut emitted = 0usize;
    for _ in 0..token_count {
        let b0 = u32::from(r.u8()?);
        let b1 = u32::from(r.u8()?);
        let b2 = u32::from(r.u8()?);
        let u24 = b0 | (b1 << 8) | (b2 << 16);
        let tile_odd = (u24 & 0x03ff) as u16;
        let tile_even = ((u24 >> 10) & 0x03ff) as u16;
        let pairs = ((u24 >> 20) + 1) as usize;
        let add = pairs * 2;
        if emitted + add > TILE_COUNT {
            return Err(Error::Malformed(
                "map-pair24-rle stream exceeds 256 tiles".into(),
            ));
        }
        let even_le = tile_even.to_le_bytes();
        let odd_le = tile_odd.to_le_bytes();
        for _ in 0..pairs {
            out.extend_from_slice(&even_le);
            out.extend_from_slice(&odd_le);
        }
        emitted += add;
    }

    if emitted != TILE_COUNT {
        return Err(Error::Malformed(
            "map-pair24-rle stream produced fewer than 256 tiles".into(),
        ));
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Decode with history (unused by this RLE codec; delegates to [`decode`]).
pub fn decode_with_history(
    src: &[u8],
    _history: &[u8],
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode(src, max_output)
}

/// Canonical deterministic encoder for `ws-map-pair24-rle`.
///
/// Input must be exactly 512 bytes (256 little-endian `u16` tile indices, each `<= 0x03ff`).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() != OUTPUT_BYTES {
        return Err(Error::InvalidField {
            what: "map-pair24-rle input must be 512 bytes (256 u16_le tiles)",
            value: src.len() as u64,
        });
    }

    let mut tiles = [0u16; TILE_COUNT];
    for (slot, chunk) in tiles.iter_mut().zip(src.chunks_exact(2)) {
        let t = u16::from_le_bytes([chunk[0], chunk[1]]);
        if t > TILE_MASK {
            return Err(Error::InvalidField {
                what: "map-pair24-rle tile index exceeds 10-bit range",
                value: u64::from(t),
            });
        }
        *slot = t;
    }

    let first = tiles[0];
    if tiles.iter().all(|&t| t == first) {
        let le = first.to_le_bytes();
        return Ok(vec![0, le[0], le[1]]);
    }

    let mut tokens: Vec<[u8; 3]> = Vec::new();
    let mut i = 0usize;
    while i < TILE_COUNT {
        let t_even = tiles[i];
        let t_odd = tiles[i + 1];
        let mut pairs = 1usize;
        while i + pairs * 2 < TILE_COUNT
            && pairs < 16
            && tiles[i + pairs * 2] == t_even
            && tiles[i + pairs * 2 + 1] == t_odd
        {
            pairs += 1;
        }
        let u24 = u32::from(t_odd) | (u32::from(t_even) << 10) | (((pairs - 1) as u32) << 20);
        tokens.push([
            (u24 & 0xff) as u8,
            ((u24 >> 8) & 0xff) as u8,
            ((u24 >> 16) & 0xff) as u8,
        ]);
        i += pairs * 2;
    }

    // With 256 tiles and max 32 tiles/token, tokens.len() is always in 8..=128.
    let mut out = Vec::with_capacity(1 + tokens.len() * 3);
    out.push((tokens.len() - 1) as u8);
    for tok in tokens {
        out.extend_from_slice(&tok);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_tiles(tiles: &[u16; TILE_COUNT]) -> Vec<u8> {
        let mut out = Vec::with_capacity(OUTPUT_BYTES);
        for &t in tiles {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out
    }

    #[test]
    fn round_trips_solid_fill_alternating_pairs_and_unique_grid() {
        let solid = pack_tiles(&[0x02a5u16; TILE_COUNT]);
        let enc_solid = encode(&solid).unwrap();
        assert_eq!(enc_solid, vec![0x00, 0xa5, 0x02]);

        let mut alt = [0u16; TILE_COUNT];
        for (i, slot) in alt.iter_mut().enumerate() {
            *slot = if i % 2 == 0 { 0x0015 } else { 0x03fe };
        }
        let alt_bytes = pack_tiles(&alt);

        let mut unique = [0u16; TILE_COUNT];
        for (i, slot) in unique.iter_mut().enumerate() {
            *slot = ((i * 3) & 0x03ff) as u16;
        }
        let unique_bytes = pack_tiles(&unique);

        for sample in [solid, alt_bytes, unique_bytes] {
            let enc = encode(&sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }
    }

    #[test]
    fn rejects_invalid_lengths_out_of_range_tiles_and_malformed_streams() {
        assert!(decode(&[], MAX_DECODED).is_err());
        assert!(decode(&[0x00, 0x01], MAX_DECODED).is_err());
        // Too few tiles (2 tokens x 1 pair each = 4 tiles < 256)
        assert!(decode(&[0x01, 0, 0, 0, 0, 0, 0], MAX_DECODED).is_err());
        // Exceeds 256 tiles (9 tokens x 16 pairs each = 288 tiles > 256)
        let mut overflow = vec![8u8];
        for _ in 0..9 {
            overflow.extend_from_slice(&[0x00, 0x00, 0xf0]);
        }
        assert!(decode(&overflow, MAX_DECODED).is_err());
        // Output cap
        assert!(decode(&[0x00, 0x01, 0x00], 511).is_err());
        // Encode length / 10-bit range checks
        assert!(encode(&[0u8; 510]).is_err());
        let mut bad = vec![0u8; OUTPUT_BYTES];
        bad[0] = 0x00;
        bad[1] = 0x04; // 0x0400 > 0x03ff
        assert!(encode(&bad).is_err());
    }
}
