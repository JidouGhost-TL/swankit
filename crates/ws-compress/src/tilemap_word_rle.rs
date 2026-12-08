//! 16-bit repeat/increment/literal word-RLE tilemap codec with a packed
//! `(width, height, flags)` `u16_le` header.
//!
//! Stream layout:
//! - Header `hdr: u16_le`:
//!   - `width = (hdr & 0x001f) + 1` (`1..=32`)
//!   - `height = ((hdr & 0x03e0) >> 5) + 1` (`1..=32`)
//!   - `flags = hdr & 0xfc00` (preserved verbatim)
//!   - `total_cells = width * height` (`1..=1024`)
//! - Body: sequence of 16-bit LE command words until `total_cells` words have
//!   been emitted:
//!   - `word & 0x8000 != 0` (repeat run): read `cnt: u16_le` (`>= 1`), emit
//!     `word & 0x3fff` repeated `cnt` times.
//!   - `word & 0x4000 != 0` (increment run): read `cnt: u16_le` (`>= 1`), emit
//!     `(word & 0x3fff) + k` for `k` in `0..cnt`.
//!   - Otherwise (`word & 0xc000 == 0`, literal): emit `word`.
//!
//! Decoded representation:
//! - Leading `hdr: u16_le` (preserving `width`, `height`, and `flags`) followed
//!   by `width * height` little-endian `u16` cell words (`2 + width * height * 2`
//!   bytes total), making `decode` and `encode` a lossless self-contained pair.

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};

/// Decode a `ws-tilemap-word-rle` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let hdr = r.u16_le()?;
    let width = usize::from(hdr & 0x001f) + 1;
    let height = usize::from((hdr & 0x03e0) >> 5) + 1;
    let total_cells = width * height;
    let out_bytes = 2 + total_cells * 2;
    if out_bytes > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: out_bytes as u64,
            limit: limit as u64,
        });
    }

    let mut out = Vec::with_capacity(out_bytes);
    out.extend_from_slice(&hdr.to_le_bytes());

    let mut emitted = 0usize;
    while emitted < total_cells {
        let word = r.u16_le()?;
        if (word & 0x8000) != 0 {
            let val = word & 0x3fff;
            let cnt = usize::from(r.u16_le()?);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "tilemap-word-rle repeat run has zero count".into(),
                ));
            }
            if emitted + cnt > total_cells {
                return Err(Error::Malformed(
                    "tilemap-word-rle repeat run exceeds tilemap cell count".into(),
                ));
            }
            let le = val.to_le_bytes();
            for _ in 0..cnt {
                out.extend_from_slice(&le);
            }
            emitted += cnt;
        } else if (word & 0x4000) != 0 {
            let val = word & 0x3fff;
            let cnt = usize::from(r.u16_le()?);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "tilemap-word-rle increment run has zero count".into(),
                ));
            }
            if emitted + cnt > total_cells {
                return Err(Error::Malformed(
                    "tilemap-word-rle increment run exceeds tilemap cell count".into(),
                ));
            }
            for k in 0..cnt {
                let cell = val.wrapping_add(k as u16);
                out.extend_from_slice(&cell.to_le_bytes());
            }
            emitted += cnt;
        } else {
            out.extend_from_slice(&word.to_le_bytes());
            emitted += 1;
        }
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

/// Deterministic greedy encoder for `ws-tilemap-word-rle`.
///
/// Input must be `2 + width * height * 2` bytes: a `u16_le` header encoding
/// `(width - 1) | ((height - 1) << 5) | flags`, followed by `width * height`
/// little-endian 14-bit cell words (`0..=0x3fff`).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() < 2 {
        return Err(Error::InvalidField {
            what: "tilemap-word-rle input must begin with 2-byte header",
            value: src.len() as u64,
        });
    }
    let hdr = u16::from_le_bytes([src[0], src[1]]);
    let width = usize::from(hdr & 0x001f) + 1;
    let height = usize::from((hdr & 0x03e0) >> 5) + 1;
    let total_cells = width * height;
    let expected_len = 2 + total_cells * 2;
    if src.len() != expected_len {
        return Err(Error::InvalidField {
            what: "tilemap-word-rle payload byte length mismatch",
            value: src.len() as u64,
        });
    }

    let mut cells = Vec::with_capacity(total_cells);
    for chunk in src[2..].chunks_exact(2) {
        let v = u16::from_le_bytes([chunk[0], chunk[1]]);
        if (v & 0xc000) != 0 {
            return Err(Error::InvalidField {
                what: "tilemap-word-rle cell value exceeds 14-bit range",
                value: u64::from(v),
            });
        }
        cells.push(v);
    }

    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(&hdr.to_le_bytes());

    let n = cells.len();
    let mut i = 0usize;
    while i < n {
        let v = cells[i];
        let mut rep = 1usize;
        while i + rep < n && cells[i + rep] == v {
            rep += 1;
        }
        let mut inc = 1usize;
        while i + inc < n && cells[i + inc] == v.wrapping_add(inc as u16) {
            inc += 1;
        }
        if rep >= 2 && rep >= inc {
            out.extend_from_slice(&(v | 0x8000).to_le_bytes());
            out.extend_from_slice(&(rep as u16).to_le_bytes());
            i += rep;
        } else if inc >= 2 {
            out.extend_from_slice(&(v | 0x4000).to_le_bytes());
            out.extend_from_slice(&(inc as u16).to_le_bytes());
            i += inc;
        } else {
            out.extend_from_slice(&v.to_le_bytes());
            i += 1;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_decoded(width: u8, height: u8, flags: u16, cells: &[u16]) -> Vec<u8> {
        let hdr = (u16::from(width - 1) & 0x1f)
            | ((u16::from(height - 1) & 0x1f) << 5)
            | (flags & 0xfc00);
        let mut raw = Vec::with_capacity(2 + cells.len() * 2);
        raw.extend_from_slice(&hdr.to_le_bytes());
        for &c in cells {
            raw.extend_from_slice(&c.to_le_bytes());
        }
        raw
    }

    #[test]
    fn round_trips_repeat_increment_literal_and_header_flags() {
        // 4x3 = 12 cells: repeat(5 x3), inc(10, 11, 12, 13), literal(0x1234), repeat(0 x4)
        let cells = [5, 5, 5, 10, 11, 12, 13, 0x1234, 0, 0, 0, 0];
        let raw = build_decoded(4, 3, 0xc000, &cells);
        let enc = encode(&raw).unwrap();
        let mut padded = enc.clone();
        padded.extend_from_slice(&[0xff, 0xee]);

        let dec = decode(&padded, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, raw);
        assert_eq!(dec.consumed, enc.len());
        let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
        assert_eq!(dec_h, dec);

        // Minimal 1x1 literal
        let raw1 = build_decoded(1, 1, 0x0000, &[0x0042]);
        let enc1 = encode(&raw1).unwrap();
        assert_eq!(enc1, vec![0x00, 0x00, 0x42, 0x00]);
        let dec1 = decode(&enc1, MAX_DECODED).unwrap();
        assert_eq!(dec1.bytes, raw1);
        assert_eq!(dec1.consumed, 4);
    }

    #[test]
    fn rejects_zero_runs_overflow_truncation_and_invalid_cells() {
        // Short header
        assert!(decode(&[], MAX_DECODED).is_err());
        assert!(decode(&[0x00], MAX_DECODED).is_err());
        // Zero repeat count
        assert!(decode(&[0x00, 0x00, 0x00, 0x80, 0x00, 0x00], MAX_DECODED).is_err());
        // Zero increment count
        assert!(decode(&[0x00, 0x00, 0x00, 0x40, 0x00, 0x00], MAX_DECODED).is_err());
        // Repeat run exceeds cell count (1x1 = 1 cell, run=2)
        assert!(decode(&[0x00, 0x00, 0x01, 0x80, 0x02, 0x00], MAX_DECODED).is_err());
        // Increment run exceeds cell count
        assert!(decode(&[0x00, 0x00, 0x01, 0x40, 0x02, 0x00], MAX_DECODED).is_err());
        // Output limit cap (1x1 needs 4 bytes)
        assert!(decode(&[0x00, 0x00, 0x01, 0x00], 3).is_err());
        // Encode length mismatch and 14-bit range check
        assert!(encode(&[]).is_err());
        assert!(encode(&[0x00, 0x00]).is_err());
        assert!(encode(&[0x00, 0x00, 0x00, 0x40]).is_err());
    }
}
