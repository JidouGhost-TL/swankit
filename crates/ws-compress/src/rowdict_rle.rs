//! Banked 4-byte 4bpp tile-row dictionary RLE stream with repeat and
//! incrementing runs.
//!
//! External dictionary addressing:
//! - A 1-byte bank selector `bank` and 14-bit row index `idx` (`0..=0x3fff`)
//!   address a 4-byte row at byte offset `(bank << 16) + idx * 4` inside the
//!   external dictionary slice.
//!
//! Stream layout:
//! - Initial `cur_bank = 0`.
//! - Sequence of tokens until `decoded_size` bytes are produced (when given)
//!   or the input slice is exhausted:
//!   - Read `word: u16_le`:
//!     - `idx = word & 0x3fff`
//!     - If `word & 0x8000 != 0`: read `cur_bank: u8`.
//!     - If `word & 0x4000 == 0` (single-row literal):
//!       emit 4 bytes at `(cur_bank << 16) + idx * 4`.
//!     - Else (`word & 0x4000 != 0`, RLE run):
//!       read `rle: u8`, `cnt = rle & 0x3f` (`1..=63`):
//!       - `rle & 0x80 != 0` (repeat run): emit row `(cur_bank, idx)` `cnt` times.
//!       - `rle & 0x40 != 0` (increment run): emit rows
//!         `(cur_bank, (idx + k) & 0x3fff)` for `k` in `0..cnt`.

use crate::{grow, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};
use std::collections::HashMap;

const ROW_BYTES: usize = 4;
const ROW_INDEX_MASK: u16 = 0x3fff;
const MAX_RUN_LEN: usize = 63;

fn lookup_row(dict: &[u8], bank: u8, idx: u16) -> Result<[u8; ROW_BYTES]> {
    let off = (usize::from(bank) << 16) + usize::from(idx & ROW_INDEX_MASK) * ROW_BYTES;
    let end = off.checked_add(ROW_BYTES).ok_or(Error::InvalidField {
        what: "rowdict-rle dictionary row out of bounds",
        value: off as u64,
    })?;
    let slice = dict.get(off..end).ok_or(Error::InvalidField {
        what: "rowdict-rle dictionary row out of bounds",
        value: off as u64,
    })?;
    Ok([slice[0], slice[1], slice[2], slice[3]])
}

/// Decode a `ws-rowdict-rle` stream against an external banked 4-byte row dictionary.
///
/// When `decoded_size` is `Some(n)`, `n` must be a multiple of 4 and decoding stops
/// as soon as `n` bytes are produced, leaving any trailing carrier bytes unconsumed.
/// When `decoded_size` is `None`, tokens are decoded until `src` is exhausted.
pub fn decode(
    src: &[u8],
    dict: &[u8],
    decoded_size: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    if dict.len() < ROW_BYTES {
        return Err(Error::InvalidField {
            what: "rowdict-rle dictionary too short",
            value: dict.len() as u64,
        });
    }
    let limit = max_output.min(MAX_DECODED);
    if let Some(target) = decoded_size {
        if !target.is_multiple_of(ROW_BYTES) {
            return Err(Error::InvalidField {
                what: "rowdict-rle decoded_size must be a multiple of 4",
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
    let mut cur_bank: u8 = 0;

    loop {
        if let Some(target) = decoded_size {
            if out.len() == target {
                break;
            }
        } else if r.pos() == src.len() {
            break;
        }

        let word = r.u16_le()?;
        let idx = word & ROW_INDEX_MASK;
        if (word & 0x8000) != 0 {
            cur_bank = r.u8()?;
        }

        if (word & 0x4000) == 0 {
            if decoded_size.is_some_and(|target| out.len() + ROW_BYTES > target) {
                return Err(Error::Malformed(
                    "rowdict-rle literal exceeds decoded_size".into(),
                ));
            }
            grow(&out, ROW_BYTES, limit)?;
            let row = lookup_row(dict, cur_bank, idx)?;
            out.extend_from_slice(&row);
        } else {
            let rle = r.u8()?;
            let cnt = usize::from(rle & 0x3f);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "rowdict-rle run has zero count".into(),
                ));
            }
            let add_bytes = cnt * ROW_BYTES;
            if decoded_size.is_some_and(|target| out.len() + add_bytes > target) {
                return Err(Error::Malformed(
                    "rowdict-rle run exceeds decoded_size".into(),
                ));
            }
            grow(&out, add_bytes, limit)?;

            if (rle & 0x80) != 0 {
                let row = lookup_row(dict, cur_bank, idx)?;
                for _ in 0..cnt {
                    out.extend_from_slice(&row);
                }
            } else if (rle & 0x40) != 0 {
                let mut cur_idx = idx;
                for _ in 0..cnt {
                    let row = lookup_row(dict, cur_bank, cur_idx)?;
                    out.extend_from_slice(&row);
                    cur_idx = cur_idx.wrapping_add(1) & ROW_INDEX_MASK;
                }
            } else {
                return Err(Error::InvalidField {
                    what: "rowdict-rle invalid RLE opcode",
                    value: u64::from(rle),
                });
            }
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

/// Deterministic greedy encoder for `ws-rowdict-rle` against an external banked
/// 4-byte row dictionary.
///
/// Every 4-byte row in `decoded` must appear at a 4-byte aligned slot within
/// the first `256 * 65536` bytes of `dict`.
pub fn encode(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    if dict.len() < ROW_BYTES {
        return Err(Error::InvalidField {
            what: "rowdict-rle dictionary too short",
            value: dict.len() as u64,
        });
    }
    if !decoded.len().is_multiple_of(ROW_BYTES) {
        return Err(Error::InvalidField {
            what: "rowdict-rle input byte length must be a multiple of 4",
            value: decoded.len() as u64,
        });
    }
    if decoded.is_empty() {
        return Ok(Vec::new());
    }

    let max_dict_bytes = dict.len().min(256 * 0x10000);
    let dict_rows = max_dict_bytes / ROW_BYTES;
    let mut index: HashMap<[u8; ROW_BYTES], (u8, u16)> = HashMap::with_capacity(dict_rows.min(65536));
    for slot in 0..dict_rows {
        let off = slot * ROW_BYTES;
        let key = [dict[off], dict[off + 1], dict[off + 2], dict[off + 3]];
        let bank = (off >> 16) as u8;
        let idx = ((off & 0xffff) >> 2) as u16;
        index.entry(key).or_insert((bank, idx));
    }

    let n_rows = decoded.len() / ROW_BYTES;
    let mut refs: Vec<(u8, u16)> = Vec::with_capacity(n_rows);
    for chunk in decoded.chunks_exact(ROW_BYTES) {
        let key = [chunk[0], chunk[1], chunk[2], chunk[3]];
        let &(bank, idx) = index.get(&key).ok_or(Error::InvalidField {
            what: "rowdict-rle row missing from dictionary",
            value: u64::from(u32::from_le_bytes(key)),
        })?;
        refs.push((bank, idx));
    }

    Ok(encode_refs(&refs))
}

/// Alias for [`encode`] highlighting the external dictionary parameter.
pub fn encode_with_dict(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    encode(decoded, dict)
}

/// Encode an explicit sequence of `(bank, row_idx)` dictionary references.
pub fn encode_refs(refs: &[(u8, u16)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(refs.len() * 2);
    let n = refs.len();
    let mut i = 0usize;
    let mut cur_bank: Option<u8> = None;

    while i < n {
        let (bk, raw_idx) = refs[i];
        let idx = raw_idx & ROW_INDEX_MASK;

        let mut rep = 1usize;
        while i + rep < n
            && rep < MAX_RUN_LEN
            && refs[i + rep].0 == bk
            && (refs[i + rep].1 & ROW_INDEX_MASK) == idx
        {
            rep += 1;
        }

        let mut inc = 1usize;
        while i + inc < n
            && inc < MAX_RUN_LEN
            && refs[i + inc].0 == bk
            && (refs[i + inc].1 & ROW_INDEX_MASK)
                == (idx.wrapping_add(inc as u16) & ROW_INDEX_MASK)
        {
            inc += 1;
        }

        let need_bank = cur_bank != Some(bk);
        let bank_bit = if need_bank { 0x8000u16 } else { 0u16 };
        if rep >= 2 && rep >= inc {
            let word = idx | 0x4000 | bank_bit;
            out.extend_from_slice(&word.to_le_bytes());
            if need_bank {
                out.push(bk);
                cur_bank = Some(bk);
            }
            out.push(0x80 | (rep as u8));
            i += rep;
        } else if inc >= 2 {
            let word = idx | 0x4000 | bank_bit;
            out.extend_from_slice(&word.to_le_bytes());
            if need_bank {
                out.push(bk);
                cur_bank = Some(bk);
            }
            out.push(0x40 | (inc as u8));
            i += inc;
        } else {
            let word = idx | bank_bit;
            out.extend_from_slice(&word.to_le_bytes());
            if need_bank {
                out.push(bk);
                cur_bank = Some(bk);
            }
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dict() -> Vec<u8> {
        let mut dict = vec![0u8; 0x20000];
        for slot in 0..(dict.len() / 4) {
            let v = (slot as u32).wrapping_mul(0x9e37_79b1) ^ 0x55aa_1234;
            dict[slot * 4..slot * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        dict
    }

    #[test]
    fn roundtrip_literals_repeats_increments_and_bank_switch() {
        let dict = sample_dict();
        let refs = vec![
            (0u8, 0u16),
            (0, 0),
            (0, 0),
            (0, 10),
            (0, 11),
            (0, 12),
            (0, 13),
            (1, 5),
            (1, 5),
            (1, 100),
            (0, 0x3ffe),
            (0, 0x3fff),
            (0, 0x0000),
        ];
        let mut raw = Vec::new();
        for &(bk, idx) in &refs {
            let off = (usize::from(bk) << 16) + usize::from(idx) * 4;
            raw.extend_from_slice(&dict[off..off + 4]);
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
    fn rejects_invalid_rle_and_oob_dict() {
        let dict = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        // Invalid RLE opcode (bits 7..6 == 00)
        assert!(decode(&[0x00, 0x40, 0x03], &dict, None, MAX_DECODED).is_err());
        // Zero count
        assert!(decode(&[0x00, 0x40, 0x80], &dict, None, MAX_DECODED).is_err());
        // OOB dictionary index
        assert!(decode(&[0x05, 0x00], &dict, None, MAX_DECODED).is_err());
        // OOB bank
        assert!(decode(&[0x00, 0x80, 0x01], &dict, None, MAX_DECODED).is_err());
        // Unaligned decoded_size
        assert!(decode(&[0x00, 0x00], &dict, Some(5), MAX_DECODED).is_err());
        // Overshooting decoded_size
        assert!(decode(&[0x00, 0x40, 0x83], &dict, Some(8), MAX_DECODED).is_err());
    }
}
