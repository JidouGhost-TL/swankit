//! 16-bit word-RLE codec decoding to a fixed 16x16 (256 x `u16_le`) 10-bit
//! tile index grid (512 bytes).
//!
//! Stream layout:
//! - Leading byte `hdr: u8`:
//!   - `hdr == 0` (solid fill, 3 bytes total): read `w: u16_le`, emit 256
//!     copies of `w & 0x03ff` as `u16_le`.
//!   - `hdr > 0` (word-RLE, `1 + 2 * (hdr + 1)` bytes total): read `hdr + 1`
//!     little-endian 16-bit tokens `w`:
//!     - `tile = w & 0x03ff` (bits `0..=9`)
//!     - `run = (w >> 10) + 1` (bits `10..=15`, `1..=64` tiles)
//!     - Emit `tile` repeated `run` times as `u16_le`.
//! - Total decoded output is always exactly 256 tile indices (512 bytes).

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};

const TILE_COUNT: usize = 256;
const OUTPUT_BYTES: usize = TILE_COUNT * 2;
const TILE_MASK: u16 = 0x03ff;

/// Decode a `ws-map-word16-rle` stream, leaving trailing carrier bytes unconsumed.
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
        let w = r.u16_le()?;
        let tile = w & TILE_MASK;
        let run = usize::from(w >> 10) + 1;
        if emitted + run > TILE_COUNT {
            return Err(Error::Malformed(
                "map-word16-rle stream exceeds 256 tiles".into(),
            ));
        }
        let le = tile.to_le_bytes();
        for _ in 0..run {
            out.extend_from_slice(&le);
        }
        emitted += run;
    }

    if emitted != TILE_COUNT {
        return Err(Error::Malformed(
            "map-word16-rle stream produced fewer than 256 tiles".into(),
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

/// Canonical deterministic encoder for `ws-map-word16-rle`.
///
/// Input must be exactly 512 bytes (256 little-endian `u16` tile indices, each `<= 0x03ff`).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() != OUTPUT_BYTES {
        return Err(Error::InvalidField {
            what: "map-word16-rle input must be 512 bytes (256 u16_le tiles)",
            value: src.len() as u64,
        });
    }

    let mut tiles = [0u16; TILE_COUNT];
    for (slot, chunk) in tiles.iter_mut().zip(src.chunks_exact(2)) {
        let t = u16::from_le_bytes([chunk[0], chunk[1]]);
        if t > TILE_MASK {
            return Err(Error::InvalidField {
                what: "map-word16-rle tile index exceeds 10-bit range",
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

    let mut tokens: Vec<u16> = Vec::new();
    let mut i = 0usize;
    while i < TILE_COUNT {
        let tile = tiles[i];
        let mut run = 1usize;
        while i + run < TILE_COUNT && run < 64 && tiles[i + run] == tile {
            run += 1;
        }
        tokens.push(tile | (((run - 1) as u16) << 10));
        i += run;
    }

    // With 256 tiles and max 64 tiles/token, tokens.len() is always in 4..=256.
    let mut out = Vec::with_capacity(1 + tokens.len() * 2);
    out.push((tokens.len() - 1) as u8);
    for tok in tokens {
        out.extend_from_slice(&tok.to_le_bytes());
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
    fn round_trips_solid_fill_runs_and_unique_grid() {
        let solid = pack_tiles(&[0x0155u16; TILE_COUNT]);
        let enc_solid = encode(&solid).unwrap();
        assert_eq!(enc_solid, vec![0x00, 0x55, 0x01]);

        let mut runs = [0u16; TILE_COUNT];
        for (i, slot) in runs.iter_mut().enumerate() {
            *slot = if i < 100 { 0x0007 } else { 0x03aa };
        }
        let runs_bytes = pack_tiles(&runs);

        let mut unique = [0u16; TILE_COUNT];
        for (i, slot) in unique.iter_mut().enumerate() {
            *slot = (i * 4) as u16;
        }
        let unique_bytes = pack_tiles(&unique);

        for sample in [solid, runs_bytes, unique_bytes] {
            let enc = encode(&sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0x12, 0x34]);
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
        // Too few tiles (2 tokens x 1 tile each = 2 < 256)
        assert!(decode(&[0x01, 0x00, 0x00, 0x01, 0x00], MAX_DECODED).is_err());
        // Exceeds 256 tiles (5 tokens x 64 tiles = 320 > 256)
        let mut overflow = vec![4u8];
        for _ in 0..5 {
            overflow.extend_from_slice(&0xfc00u16.to_le_bytes());
        }
        assert!(decode(&overflow, MAX_DECODED).is_err());
        // Output cap
        assert!(decode(&[0x00, 0x01, 0x00], 511).is_err());
        // Encode length / 10-bit range checks
        assert!(encode(&[0u8; 514]).is_err());
        let mut bad = vec![0u8; OUTPUT_BYTES];
        bad[0] = 0x00;
        bad[1] = 0x04;
        assert!(encode(&bad).is_err());
    }
}
