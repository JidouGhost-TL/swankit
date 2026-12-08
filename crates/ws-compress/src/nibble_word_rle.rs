//! 8-mode MSB-first nibble-stream 16-bit word RLE/packing codec.
//!
//! Stream layout:
//! - 9-byte little-endian header:
//!   - `hdr_type: u8` (`0x01`)
//!   - `num_pkts: u16_le` (`1..=65535`)
//!   - `out_bytes: u16_le` (non-zero even decoded byte length, `2..=65534`)
//!   - `reserved: u16_le` (`0x0000`)
//!   - `default_word: u16_le` (16-bit LE fill word emitted by mode `0`)
//! - MSB-first nibble stream starting at byte `+9` (high nibble first, multi-nibble
//!   fields assembled big-endian; trailing low nibble zero-padded if odd count).
//! - Each of `num_pkts` packets reads:
//!   1. `mode` (4 bits, `0..=7`)
//!   2. `count` (4 bits; if `0`, read extended 8-bit `count` in `1..=255`)
//!   3. `count` 16-bit little-endian words according to `mode`:
//!      - `0`: `default_word` repeated `count` times
//!      - `1`: `0x0000` repeated `count` times
//!      - `2`: single 16-bit word repeated `count` times
//!      - `3`: `count` × 8-bit values zero-extended (`0x0000 | b`)
//!      - `4`: `count` × 8-bit values byte-duplicated (`(b << 8) | b`)
//!      - `5`: `count` × 12-bit values zero-extended (`v`)
//!      - `6`: `count` × 12-bit values left-shifted by 4 (`v << 4`)
//!      - `7`: `count` × 16-bit literal words

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};
use std::collections::BTreeMap;

struct NibbleReader<'a> {
    reader: Reader<'a>,
    cur: u8,
    has_low: bool,
}

impl<'a> NibbleReader<'a> {
    fn new(reader: Reader<'a>) -> Self {
        Self {
            reader,
            cur: 0,
            has_low: false,
        }
    }

    fn read_nibbles(&mut self, count: usize) -> Result<u16> {
        let mut val = 0u16;
        for _ in 0..count {
            let nib = if !self.has_low {
                let byte = self.reader.u8()?;
                self.cur = byte;
                self.has_low = true;
                byte >> 4
            } else {
                self.has_low = false;
                self.cur & 0x0f
            };
            val = (val << 4) | u16::from(nib);
        }
        Ok(val)
    }

    fn consumed(&self) -> usize {
        self.reader.pos()
    }
}

/// Decode a `ws-nibble-word-rle` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let hdr_type = r.u8()?;
    let num_pkts = usize::from(r.u16_le()?);
    let out_bytes = usize::from(r.u16_le()?);
    let reserved = r.u16_le()?;
    let default_word = r.u16_le()?;

    if hdr_type != 0x01 {
        return Err(Error::InvalidField {
            what: "nibble-word-rle header type",
            value: u64::from(hdr_type),
        });
    }
    if reserved != 0 {
        return Err(Error::InvalidField {
            what: "nibble-word-rle reserved header field",
            value: u64::from(reserved),
        });
    }
    if num_pkts == 0 {
        return Err(Error::InvalidField {
            what: "nibble-word-rle packet count",
            value: 0,
        });
    }
    if out_bytes == 0 || (out_bytes & 1) != 0 {
        return Err(Error::InvalidField {
            what: "nibble-word-rle output byte length",
            value: out_bytes as u64,
        });
    }
    if out_bytes > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: out_bytes as u64,
            limit: limit as u64,
        });
    }

    let target_words = out_bytes / 2;
    let mut nib = NibbleReader::new(r);
    let mut out = Vec::with_capacity(out_bytes);
    let mut emitted_words = 0usize;

    for _ in 0..num_pkts {
        let mode = nib.read_nibbles(1)?;
        if mode > 7 {
            return Err(Error::InvalidField {
                what: "nibble-word-rle packet mode",
                value: u64::from(mode),
            });
        }
        let mut cnt = usize::from(nib.read_nibbles(1)?);
        if cnt == 0 {
            cnt = usize::from(nib.read_nibbles(2)?);
            if cnt == 0 {
                return Err(Error::Malformed(
                    "nibble-word-rle extended packet count is zero".into(),
                ));
            }
        }
        if emitted_words + cnt > target_words {
            return Err(Error::Malformed(
                "nibble-word-rle decoded output exceeds header out_bytes".into(),
            ));
        }

        match mode {
            0 => {
                let le = default_word.to_le_bytes();
                for _ in 0..cnt {
                    out.extend_from_slice(&le);
                }
            }
            1 => {
                out.resize(out.len() + cnt * 2, 0);
            }
            2 => {
                let le = nib.read_nibbles(4)?.to_le_bytes();
                for _ in 0..cnt {
                    out.extend_from_slice(&le);
                }
            }
            3 => {
                for _ in 0..cnt {
                    let b = nib.read_nibbles(2)? as u8;
                    out.extend_from_slice(&[b, 0]);
                }
            }
            4 => {
                for _ in 0..cnt {
                    let b = nib.read_nibbles(2)? as u8;
                    out.extend_from_slice(&[b, b]);
                }
            }
            5 => {
                for _ in 0..cnt {
                    let v = nib.read_nibbles(3)?;
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            6 => {
                for _ in 0..cnt {
                    let v = nib.read_nibbles(3)? << 4;
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            7 => {
                for _ in 0..cnt {
                    let v = nib.read_nibbles(4)?;
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            _ => unreachable!(),
        }
        emitted_words += cnt;
    }

    if out.len() != out_bytes {
        return Err(Error::Malformed(
            "nibble-word-rle output length does not match header out_bytes".into(),
        ));
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: nib.consumed(),
    })
}

/// Decode with history (unused by this word-RLE codec; delegates to [`decode`]).
pub fn decode_with_history(
    src: &[u8],
    _history: &[u8],
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode(src, max_output)
}

fn word_lit_mode(w: u16) -> u8 {
    if (w >> 8) == 0 {
        3
    } else if (w & 0xff) == (w >> 8) {
        4
    } else if (w & 0xf000) == 0 {
        5
    } else if (w & 0x000f) == 0 {
        6
    } else {
        7
    }
}

fn mode_nibbles_per_word(mode: u8) -> usize {
    match mode {
        3 | 4 => 2,
        5 | 6 => 3,
        _ => 4,
    }
}

fn push_nibbles(nibbles: &mut Vec<u8>, val: u16, count: usize) {
    for i in (0..count).rev() {
        nibbles.push(((val >> (i * 4)) & 0x0f) as u8);
    }
}

/// Deterministic greedy encoder for `ws-nibble-word-rle`.
///
/// Input must have a non-empty even byte length `<= 65534`.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.is_empty() || (src.len() & 1) != 0 || src.len() > 0xfffe {
        return Err(Error::InvalidField {
            what: "nibble-word-rle input must be non-empty even length <= 65534",
            value: src.len() as u64,
        });
    }

    let words: Vec<u16> = src
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let n = words.len();

    // Select default_word = most frequent non-zero word (tie-break: lowest value; 0 if all zeros).
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    for &w in &words {
        if w != 0 {
            *counts.entry(w).or_insert(0) += 1;
        }
    }
    let default_word = counts
        .into_iter()
        .fold((0u16, 0usize), |(best_w, best_c), (w, c)| {
            if c > best_c {
                (w, c)
            } else {
                (best_w, best_c)
            }
        })
        .0;

    let mut packets: Vec<(u8, Vec<u16>)> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let w = words[i];
        let mut run = 1usize;
        while i + run < n && run < 255 && words[i + run] == w {
            run += 1;
        }

        if w == 0 {
            packets.push((1, vec![0; run]));
            i += run;
            continue;
        }
        if w == default_word {
            packets.push((0, vec![default_word; run]));
            i += run;
            continue;
        }
        let m = word_lit_mode(w);
        if run >= 3 || (run == 2 && mode_nibbles_per_word(m) >= 3) {
            packets.push((2, vec![w; run]));
            i += run;
            continue;
        }

        let mut lit_words = vec![w];
        i += 1;
        while i < n && lit_words.len() < 255 {
            let nw = words[i];
            if nw == 0 || nw == default_word {
                break;
            }
            if i + 2 < n && words[i + 1] == nw && words[i + 2] == nw {
                break;
            }
            if word_lit_mode(nw) != m {
                break;
            }
            lit_words.push(nw);
            i += 1;
        }
        packets.push((m, lit_words));
    }

    let mut nibbles = Vec::with_capacity(n * 2);
    for (mode, vals) in &packets {
        let cnt = vals.len();
        push_nibbles(&mut nibbles, u16::from(*mode), 1);
        if cnt <= 15 {
            push_nibbles(&mut nibbles, cnt as u16, 1);
        } else {
            push_nibbles(&mut nibbles, 0, 1);
            push_nibbles(&mut nibbles, cnt as u16, 2);
        }
        match *mode {
            0 | 1 => {}
            2 => push_nibbles(&mut nibbles, vals[0], 4),
            3 | 4 => {
                for &v in vals {
                    push_nibbles(&mut nibbles, v & 0xff, 2);
                }
            }
            5 => {
                for &v in vals {
                    push_nibbles(&mut nibbles, v & 0x0fff, 3);
                }
            }
            6 => {
                for &v in vals {
                    push_nibbles(&mut nibbles, (v >> 4) & 0x0fff, 3);
                }
            }
            7 => {
                for &v in vals {
                    push_nibbles(&mut nibbles, v, 4);
                }
            }
            _ => unreachable!(),
        }
    }

    if (nibbles.len() & 1) != 0 {
        nibbles.push(0);
    }
    let mut out = Vec::with_capacity(9 + nibbles.len() / 2);
    out.push(0x01);
    out.extend_from_slice(&(packets.len() as u16).to_le_bytes());
    out.extend_from_slice(&(src.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&default_word.to_le_bytes());
    for pair in nibbles.chunks_exact(2) {
        out.push((pair[0] << 4) | pair[1]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_eight_modes_and_extended_counts() {
        let mut words: Vec<u16> = Vec::new();
        // Mode 0 (default_word = 0xffff, most frequent non-zero)
        words.extend(std::iter::repeat_n(0xffffu16, 20));
        // Mode 1 (0x0000 extended count > 15)
        words.extend(std::iter::repeat_n(0x0000u16, 18));
        // Mode 2 (word RLE)
        words.extend(std::iter::repeat_n(0x1234u16, 4));
        // Mode 3 (8-bit lo)
        words.extend_from_slice(&[0x0005, 0x007a, 0x00fe]);
        // Mode 4 (8-bit dup)
        words.extend_from_slice(&[0x3333, 0xabab]);
        // Mode 5 (12-bit lo)
        words.extend_from_slice(&[0x0123, 0x0abc]);
        // Mode 6 (12-bit hi4)
        words.extend_from_slice(&[0x1230, 0xabc0]);
        // Mode 7 (16-bit raw)
        words.extend_from_slice(&[0x9abc, 0xdef1]);

        let mut raw = Vec::with_capacity(words.len() * 2);
        for w in words {
            raw.extend_from_slice(&w.to_le_bytes());
        }

        let enc = encode(&raw).unwrap();
        let mut padded = enc.clone();
        padded.extend_from_slice(&[0xde, 0xad]);

        let dec = decode(&padded, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, raw);
        assert_eq!(dec.consumed, enc.len());
        let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
        assert_eq!(dec_h, dec);
    }

    #[test]
    fn rejects_invalid_headers_modes_counts_and_truncation() {
        // Truncated header
        assert!(decode(&[], MAX_DECODED).is_err());
        assert!(decode(&[0x01; 8], MAX_DECODED).is_err());
        // Bad hdr_type
        assert!(decode(
            &[0x02, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11],
            MAX_DECODED
        )
        .is_err());
        // Non-zero reserved
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00, 0x11],
            MAX_DECODED
        )
        .is_err());
        // Zero num_pkts
        assert!(decode(
            &[0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
            MAX_DECODED
        )
        .is_err());
        // Odd out_bytes
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11],
            MAX_DECODED
        )
        .is_err());
        // Invalid mode >= 8 (mode=8, cnt=1 -> 0x81)
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81],
            MAX_DECODED
        )
        .is_err());
        // Zero extended count (mode=1, cnt=0, ext=0x00 -> 0x10, 0x00)
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00],
            MAX_DECODED
        )
        .is_err());
        // Output exceeds out_bytes (mode=1, cnt=2, out_bytes=2)
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12],
            MAX_DECODED
        )
        .is_err());
        // Output underflows out_bytes (mode=1, cnt=1, out_bytes=4)
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11],
            MAX_DECODED
        )
        .is_err());
        // Output limit exceeded
        assert!(decode(
            &[0x01, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12],
            2
        )
        .is_err());
        // Invalid encode inputs
        assert!(encode(&[]).is_err());
        assert!(encode(&[0x01, 0x02, 0x03]).is_err());
    }
}
