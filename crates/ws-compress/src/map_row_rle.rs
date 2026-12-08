//! Row-deduplicated PackBits-RLE 2D tilemap codec (`ws-map-row-rle`).
//!
//! Compressed stream layout:
//! - Header (`4 + 2 * height` bytes):
//!   - `width: u16_le` at `+0` (`>= 1`, bytes per decoded row)
//!   - `height: u16_le` at `+2` (`>= 1`, number of rows)
//!   - `row_ptr[0..height]: u16_le` at `+4` — byte offset of each row's
//!     PackBits-RLE stream relative to `stream_start + 4`. Identical rows may
//!     share the same pointer offset.
//! - Per-row PackBits-RLE stream (decodes until `width` bytes are produced):
//!   - Read command byte `cmd: u8`:
//!     - `cmd & 0x80 != 0` (repeat run): `count = (cmd & 0x7F) + 1` (`1..=128`),
//!       read `val: u8`, emit `val` repeated `count` times.
//!     - `cmd & 0x80 == 0` (literal run): `count = cmd + 1` (`1..=128`),
//!       copy `count` raw bytes directly to output.
//!
//! Decoded payload layout:
//! - `<width: u16_le, height: u16_le>` followed by `width * height` row-major
//!   bytes, making decode/encode a self-contained lossless bijection.

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};
use std::collections::HashMap;

const HEADER_BYTES: usize = 4;

fn decode_packbits_row(src: &[u8], start: usize, width: usize, out: &mut Vec<u8>) -> Result<usize> {
    let mut pos = start;
    let mut row_len = 0usize;
    while row_len < width {
        let Some(&cmd) = src.get(pos) else {
            return Err(Error::Truncated {
                offset: pos,
                needed: 1,
                available: 0,
            });
        };
        pos += 1;
        if (cmd & 0x80) != 0 {
            let count = usize::from(cmd & 0x7f) + 1;
            let Some(&val) = src.get(pos) else {
                return Err(Error::Truncated {
                    offset: pos,
                    needed: 1,
                    available: 0,
                });
            };
            pos += 1;
            if row_len + count > width {
                return Err(Error::Malformed(
                    "map-row-rle repeat run exceeds row width".into(),
                ));
            }
            out.resize(out.len() + count, val);
            row_len += count;
        } else {
            let count = usize::from(cmd) + 1;
            let end = pos.checked_add(count).ok_or(Error::Truncated {
                offset: pos,
                needed: count,
                available: src.len().saturating_sub(pos),
            })?;
            let Some(lit) = src.get(pos..end) else {
                return Err(Error::Truncated {
                    offset: pos,
                    needed: count,
                    available: src.len().saturating_sub(pos),
                });
            };
            if row_len + count > width {
                return Err(Error::Malformed(
                    "map-row-rle literal run exceeds row width".into(),
                ));
            }
            out.extend_from_slice(lit);
            pos = end;
            row_len += count;
        }
    }
    Ok(pos)
}

/// Decode a `ws-map-row-rle` stream into `<width: u16_le, height: u16_le> + width * height`
/// bytes, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let width_u16 = r.u16_le()?;
    let height_u16 = r.u16_le()?;
    let width = usize::from(width_u16);
    let height = usize::from(height_u16);
    if width == 0 || height == 0 {
        return Err(Error::InvalidField {
            what: "map-row-rle dimensions must be non-zero",
            value: (u64::from(height_u16) << 16) | u64::from(width_u16),
        });
    }

    let grid_bytes = width
        .checked_mul(height)
        .and_then(|n| n.checked_add(HEADER_BYTES))
        .ok_or(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: u64::MAX,
            limit: limit as u64,
        })?;
    if grid_bytes > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: grid_bytes as u64,
            limit: limit as u64,
        });
    }

    let table_bytes = height.checked_mul(2).ok_or(Error::Truncated {
        offset: HEADER_BYTES,
        needed: usize::MAX,
        available: src.len().saturating_sub(HEADER_BYTES),
    })?;
    let header_end = HEADER_BYTES + table_bytes;
    if src.len() < header_end {
        return Err(Error::Truncated {
            offset: HEADER_BYTES,
            needed: table_bytes,
            available: src.len().saturating_sub(HEADER_BYTES),
        });
    }

    let mut ptrs = Vec::with_capacity(height);
    for _ in 0..height {
        ptrs.push(r.u16_le()?);
    }

    let mut out = Vec::with_capacity(grid_bytes);
    out.extend_from_slice(&width_u16.to_le_bytes());
    out.extend_from_slice(&height_u16.to_le_bytes());

    let mut max_end = header_end;
    for ptr in ptrs {
        let rp = HEADER_BYTES + usize::from(ptr);
        if rp < header_end || rp >= src.len() {
            return Err(Error::InvalidField {
                what: "map-row-rle row pointer out of bounds",
                value: u64::from(ptr),
            });
        }
        let end = decode_packbits_row(src, rp, width, &mut out)?;
        if end > max_end {
            max_end = end;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: max_end,
    })
}

/// Decode with history (unused by this row-RLE codec; delegates to [`decode`]).
pub fn decode_with_history(
    src: &[u8],
    _history: &[u8],
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode(src, max_output)
}

fn encode_packbits_row(row: &[u8], out: &mut Vec<u8>) {
    let n = row.len();
    let mut i = 0usize;
    while i < n {
        let mut rlen = 1usize;
        while i + rlen < n && row[i + rlen] == row[i] && rlen < 128 {
            rlen += 1;
        }
        if rlen >= 3 {
            out.push(0x80 | ((rlen - 1) as u8));
            out.push(row[i]);
            i += rlen;
        } else {
            let start = i;
            while i < n && (i - start) < 127 {
                let mut r = 1usize;
                while i + r < n && row[i + r] == row[i] && r < 3 {
                    r += 1;
                }
                if r >= 3 {
                    break;
                }
                i += 1;
            }
            out.push(((i - start) - 1) as u8);
            out.extend_from_slice(&row[start..i]);
        }
    }
}

/// Canonical deterministic encoder for `ws-map-row-rle`.
///
/// Expects `<width: u16_le, height: u16_le> + width * height` bytes.
/// Uses global first-occurrence row deduplication and PackBits RLE
/// (`min_run = 3`, `max_run = 128`, `max_lit = 127`).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() < HEADER_BYTES {
        return Err(Error::InvalidField {
            what: "map-row-rle input too short for 4-byte dimension header",
            value: src.len() as u64,
        });
    }
    let width_u16 = u16::from_le_bytes([src[0], src[1]]);
    let height_u16 = u16::from_le_bytes([src[2], src[3]]);
    let width = usize::from(width_u16);
    let height = usize::from(height_u16);
    if width == 0 || height == 0 {
        return Err(Error::InvalidField {
            what: "map-row-rle dimensions must be non-zero",
            value: (u64::from(height_u16) << 16) | u64::from(width_u16),
        });
    }
    let expected = width
        .checked_mul(height)
        .and_then(|n| n.checked_add(HEADER_BYTES))
        .ok_or(Error::InvalidField {
            what: "map-row-rle dimension product overflow",
            value: src.len() as u64,
        })?;
    if src.len() != expected {
        return Err(Error::InvalidField {
            what: "map-row-rle input byte length does not match 4 + width * height",
            value: src.len() as u64,
        });
    }

    let base = height.checked_mul(2).ok_or(Error::InvalidField {
        what: "map-row-rle row pointer table exceeds 16-bit offset range",
        value: height as u64,
    })?;
    if base > usize::from(u16::MAX) {
        return Err(Error::InvalidField {
            what: "map-row-rle row pointer table exceeds 16-bit offset range",
            value: base as u64,
        });
    }

    let mut ptrs: Vec<u16> = Vec::with_capacity(height);
    let mut payload: Vec<u8> = Vec::new();
    let mut seen: HashMap<&[u8], u16> = HashMap::with_capacity(height);

    for row in src[HEADER_BYTES..].chunks_exact(width) {
        if let Some(&ptr) = seen.get(row) {
            ptrs.push(ptr);
        } else {
            let off = base + payload.len();
            let ptr = u16::try_from(off).map_err(|_| Error::InvalidField {
                what: "map-row-rle row offset exceeds 16-bit pointer range",
                value: off as u64,
            })?;
            seen.insert(row, ptr);
            ptrs.push(ptr);
            encode_packbits_row(row, &mut payload);
        }
    }

    let mut out = Vec::with_capacity(HEADER_BYTES + base + payload.len());
    out.extend_from_slice(&width_u16.to_le_bytes());
    out.extend_from_slice(&height_u16.to_le_bytes());
    for ptr in ptrs {
        out.extend_from_slice(&ptr.to_le_bytes());
    }
    out.extend_from_slice(&payload);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_map(w: u16, h: u16, rows: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        for r in rows {
            assert_eq!(r.len(), usize::from(w));
            out.extend_from_slice(r);
        }
        out
    }

    #[test]
    fn roundtrips_dedup_runs_literals_and_long_rows() {
        let row_a = vec![0x11u8; 32];
        let mut row_b = (0..32u8).collect::<Vec<_>>();
        row_b[10..15].fill(0xaa);
        let row_c: Vec<u8> = (0..32u8)
            .map(|i| if i % 4 < 2 { 0x55 } else { i })
            .collect();
        let small = pack_map(
            32,
            5,
            &[
                row_a.clone(),
                row_b.clone(),
                row_a.clone(),
                row_c.clone(),
                row_b.clone(),
            ],
        );

        // Long row > 128 bytes exercising max_run=128 and max_lit=127 caps.
        let mut long_row = (0..=254u8).collect::<Vec<_>>();
        long_row[200..255].fill(0x7f);
        let long_solid = vec![0x33u8; 255];
        let large = pack_map(255, 3, &[long_solid.clone(), long_row, long_solid]);

        for sample in [small, large] {
            let enc = encode(&sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }

        // Verify row deduplication actually shares pointer offsets.
        let dup_map = pack_map(8, 3, &[vec![1; 8], vec![2; 8], vec![1; 8]]);
        let enc = encode(&dup_map).unwrap();
        let p0 = u16::from_le_bytes([enc[4], enc[5]]);
        let p2 = u16::from_le_bytes([enc[8], enc[9]]);
        assert_eq!(p0, 6);
        assert_eq!(p0, p2);
    }

    #[test]
    fn rejects_invalid_headers_pointers_overshoots_and_limits() {
        assert!(decode(&[], MAX_DECODED).is_err());
        // Zero dimensions
        assert!(decode(&[0, 0, 1, 0], MAX_DECODED).is_err());
        assert!(decode(&[1, 0, 0, 0], MAX_DECODED).is_err());
        // Truncated pointer table
        assert!(decode(&[4, 0, 2, 0, 4, 0], MAX_DECODED).is_err());
        // Row pointer pointing inside pointer table
        assert!(decode(&[4, 0, 1, 0, 0, 0, 0x83, 0x00], MAX_DECODED).is_err());
        // Row pointer OOB
        assert!(decode(&[4, 0, 1, 0, 0x20, 0x00, 0x83, 0x00], MAX_DECODED).is_err());
        // Repeat run overshoots width (width=3, count=4)
        assert!(decode(&[3, 0, 1, 0, 2, 0, 0x83, 0x55], MAX_DECODED).is_err());
        // Literal run overshoots width (width=2, count=3)
        assert!(decode(&[2, 0, 1, 0, 2, 0, 0x02, 1, 2, 3], MAX_DECODED).is_err());
        // Output limit exceeded
        assert!(decode(&[4, 0, 1, 0, 2, 0, 0x83, 0x55], 7).is_err());
        // Encode validation
        assert!(encode(&[1, 2]).is_err());
        assert!(encode(&[0, 0, 1, 0]).is_err());
        assert!(encode(&[2, 0, 2, 0, 1, 2, 3]).is_err());
    }
}
