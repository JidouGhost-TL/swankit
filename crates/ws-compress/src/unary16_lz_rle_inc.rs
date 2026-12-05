//! Unary-prefix 16-bit-LSB flag-word LZ77 + RLE + incrementing-run codec.
//!
//! Stream layout:
//! - Control bits are read LSB-first from 16-bit little-endian flag words
//!   refilled on demand whenever the shift register is exhausted.
//! - Each token begins with a unary prefix (up to 5 bits), followed immediately
//!   by its payload bytes from the input stream:
//!   - `0`     : 1-byte literal (`b`)
//!   - `10`    : 1-byte short LZ (`dist = (x >> 4) + 1`, `len = (x & 0x0f) + 1`)
//!   - `110`   : 2-byte long LZ (`dist = b0 + 1`, `len = b1 + 1`)
//!   - `1110`  : 2-byte RLE fill (`val = b0`, `len = b1 + 1`)
//!   - `11110` : 2-byte incrementing run (`start = b0`, `len = b1 + 1`, mod-256 wrap)
//!   - `11111` : end-of-stream marker (remaining bits in the current flag word
//!     are discarded)

use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Reader, Result};

struct FlagReader<'a> {
    reader: Reader<'a>,
    bits: u16,
    remaining: u8,
}

impl<'a> FlagReader<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self {
            reader: Reader::new(src),
            bits: 0,
            remaining: 0,
        }
    }

    fn next_bit(&mut self) -> Result<u8> {
        if self.remaining == 0 {
            self.bits = self.reader.u16_le()?;
            self.remaining = 16;
        }
        let bit = (self.bits & 1) as u8;
        self.bits >>= 1;
        self.remaining -= 1;
        Ok(bit)
    }

    fn u8(&mut self) -> Result<u8> {
        self.reader.u8()
    }

    fn pos(&self) -> usize {
        self.reader.pos()
    }
}

/// Decode a `ws-unary16-lz-rle-inc` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with prior output history available to back-references.
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = FlagReader::new(src);
    let mut out = Vec::new();

    loop {
        if r.next_bit()? == 0 {
            // 0: 1-byte literal
            let b = r.u8()?;
            grow(&out, 1, limit)?;
            out.push(b);
        } else if r.next_bit()? == 0 {
            // 10: 1-byte short LZ (dist 1..=16, len 1..=16)
            let x = r.u8()?;
            let dist = usize::from(x >> 4) + 1;
            let len = usize::from(x & 0x0f) + 1;
            copy_match(&mut out, history, dist, len, limit)?;
        } else if r.next_bit()? == 0 {
            // 110: 2-byte long LZ (dist 1..=256, len 1..=256)
            let dist = usize::from(r.u8()?) + 1;
            let len = usize::from(r.u8()?) + 1;
            copy_match(&mut out, history, dist, len, limit)?;
        } else if r.next_bit()? == 0 {
            // 1110: 2-byte RLE fill (val, len 1..=256)
            let val = r.u8()?;
            let len = usize::from(r.u8()?) + 1;
            grow(&out, len, limit)?;
            out.resize(out.len() + len, val);
        } else if r.next_bit()? == 0 {
            // 11110: 2-byte incrementing run (start, len 1..=256, mod-256 wrap)
            let start = r.u8()?;
            let len = usize::from(r.u8()?) + 1;
            grow(&out, len, limit)?;
            for k in 0..len {
                out.push(start.wrapping_add(k as u8));
            }
        } else {
            // 11111: EOF
            break;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

struct FlagWriter {
    out: Vec<u8>,
    flag_pos: Option<usize>,
    flag_val: u16,
    bit_idx: u8,
}

impl FlagWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            flag_pos: None,
            flag_val: 0,
            bit_idx: 16,
        }
    }

    fn put_bit(&mut self, bit: u8) {
        if self.bit_idx == 16 {
            if let Some(pos) = self.flag_pos {
                self.out[pos..pos + 2].copy_from_slice(&self.flag_val.to_le_bytes());
            }
            self.flag_pos = Some(self.out.len());
            self.out.extend_from_slice(&[0, 0]);
            self.flag_val = 0;
            self.bit_idx = 0;
        }
        if bit != 0 {
            self.flag_val |= 1u16 << self.bit_idx;
        }
        self.bit_idx += 1;
    }

    fn put_bits(&mut self, bits: &[u8]) {
        for &b in bits {
            self.put_bit(b);
        }
    }

    fn push(&mut self, byte: u8) {
        self.out.push(byte);
    }

    fn finish(mut self) -> Vec<u8> {
        self.put_bits(&[1, 1, 1, 1, 1]);
        if let Some(pos) = self.flag_pos {
            self.out[pos..pos + 2].copy_from_slice(&self.flag_val.to_le_bytes());
        }
        self.out
    }
}

#[derive(Clone, Copy)]
enum Candidate {
    Literal,
    ShortLz { dist: usize, len: usize },
    LongLz { dist: usize, len: usize },
    Rle { len: usize },
    Inc { len: usize },
}

/// Deterministic greedy encoder for `ws-unary16-lz-rle-inc`.
///
/// Allocates 16-bit LE flag words lazily on the first bit of each 16-bit group,
/// matching the decoder's exact refill position relative to interleaved payload bytes.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let n = src.len();
    let mut w = FlagWriter::with_capacity(n + 8);
    let mut i = 0usize;

    while i < n {
        let v = src[i];

        // 1. RLE fill length (max 256)
        let mut rle_len = 1usize;
        while i + rle_len < n && rle_len < 256 && src[i + rle_len] == v {
            rle_len += 1;
        }

        // 2. Incrementing run length (max 256, mod-256 wrap)
        let mut inc_len = 1usize;
        while i + inc_len < n
            && inc_len < 256
            && src[i + inc_len] == v.wrapping_add(inc_len as u8)
        {
            inc_len += 1;
        }

        // 3. Best short LZ (dist 1..=16, len 1..=16) and long LZ (dist 1..=256, len 1..=256)
        let mut best_s_len = 0usize;
        let mut best_s_dist = 0usize;
        let mut best_l_len = 0usize;
        let mut best_l_dist = 0usize;
        let max_dist = i.min(256);
        let max_ml = (n - i).min(256);
        for dist in 1..=max_dist {
            if src[i - dist] != v {
                continue;
            }
            let mut ml = 1usize;
            while ml < max_ml && src[i + ml] == src[i - dist + ml] {
                ml += 1;
            }
            if dist <= 16 {
                let sml = ml.min(16);
                if sml > best_s_len {
                    best_s_len = sml;
                    best_s_dist = dist;
                }
            }
            if ml > best_l_len {
                best_l_len = ml;
                best_l_dist = dist;
            }
            if ml == 256 {
                break;
            }
        }

        // Select candidate minimizing cost_bits / emit_len using exact integer cross-multiplication:
        //   Literal:  9 / 1
        //   Short LZ: 10 / len (len >= 2)
        //   Long LZ:  19 / len (len >= 3)
        //   RLE:      20 / len (len >= 3)
        //   INC:      21 / len (len >= 3)
        let mut best = Candidate::Literal;
        let mut best_cost = 9usize;
        let mut best_len = 1usize;

        if best_s_len >= 2 && 10 * best_len < best_cost * best_s_len {
            best = Candidate::ShortLz {
                dist: best_s_dist,
                len: best_s_len,
            };
            best_cost = 10;
            best_len = best_s_len;
        }
        if best_l_len >= 3 && 19 * best_len < best_cost * best_l_len {
            best = Candidate::LongLz {
                dist: best_l_dist,
                len: best_l_len,
            };
            best_cost = 19;
            best_len = best_l_len;
        }
        if rle_len >= 3 && 20 * best_len < best_cost * rle_len {
            best = Candidate::Rle { len: rle_len };
            best_cost = 20;
            best_len = rle_len;
        }
        if inc_len >= 3 && 21 * best_len < best_cost * inc_len {
            best = Candidate::Inc { len: inc_len };
            best_len = inc_len;
        }

        match best {
            Candidate::Literal => {
                w.put_bit(0);
                w.push(v);
            }
            Candidate::ShortLz { dist, len } => {
                w.put_bits(&[1, 0]);
                w.push((((dist - 1) as u8) << 4) | ((len - 1) as u8));
            }
            Candidate::LongLz { dist, len } => {
                w.put_bits(&[1, 1, 0]);
                w.push((dist - 1) as u8);
                w.push((len - 1) as u8);
            }
            Candidate::Rle { len } => {
                w.put_bits(&[1, 1, 1, 0]);
                w.push(v);
                w.push((len - 1) as u8);
            }
            Candidate::Inc { len } => {
                w.put_bits(&[1, 1, 1, 1, 0]);
                w.push(v);
                w.push((len - 1) as u8);
            }
        }
        i += best_len;
    }

    Ok(w.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_opcodes_and_trailing_carrier_bytes() {
        let mut raw = Vec::new();
        // Literals
        raw.extend_from_slice(&[0x13, 0x57, 0x9b, 0xdf]);
        // Incrementing run with mod-256 wrap
        for k in 0u8..20 {
            raw.push(0xf8u8.wrapping_add(k));
        }
        // RLE fill
        raw.extend_from_slice(&[0x42; 30]);
        // Short LZ back-reference (dist <= 16)
        raw.extend_from_slice(&[0x10, 0x20, 0x30, 0x40, 0x10, 0x20, 0x30, 0x40]);
        // Long LZ back-reference (dist > 16)
        raw.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
        for k in 0u8..40 {
            raw.push(k.wrapping_mul(3));
        }
        raw.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee]);

        let enc = encode(&raw).unwrap();
        let mut padded = enc.clone();
        padded.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

        let dec = decode(&padded, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, raw);
        assert_eq!(dec.consumed, enc.len());

        // Empty input round-trip
        let enc_empty = encode(&[]).unwrap();
        assert_eq!(enc_empty, vec![0x1f, 0x00]);
        let dec_empty = decode(&enc_empty, MAX_DECODED).unwrap();
        assert!(dec_empty.bytes.is_empty());
        assert_eq!(dec_empty.consumed, 2);
    }

    #[test]
    fn decode_with_history_supports_prior_bytes() {
        // 10 (short LZ: dist=3, len=3) + 11111 (EOF) -> bits: 1,0, 1,1,1,1,1 = 0b0111_1101 = 0x007d
        let stream = [0x7d, 0x00, 0x22];
        let dec = decode_with_history(&stream, &[0x11, 0x22, 0x33], MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, vec![0x11, 0x22, 0x33]);
        assert_eq!(dec.consumed, 3);
    }

    #[test]
    fn rejects_truncation_oob_distance_and_output_limit() {
        // Empty / truncated flag word
        assert!(decode(&[], MAX_DECODED).is_err());
        assert!(decode(&[0x00], MAX_DECODED).is_err());
        // Literal missing payload byte (bits = 0)
        assert!(decode(&[0x00, 0x00], MAX_DECODED).is_err());
        // Short LZ with empty output (dist=1 > 0): bits 1,0 + 11111 = 0x007d
        assert!(decode(&[0x7d, 0x00, 0x00], MAX_DECODED).is_err());
        // Long LZ with empty output: bits 1,1,0 + 11111 = 0x00fb
        assert!(decode(&[0xfb, 0x00, 0x00, 0x00], MAX_DECODED).is_err());
        // Output limit exceeded by RLE fill: bits 1,1,1,0 + 11111 = 0x01f7, val=0xaa, len=10
        assert!(decode(&[0xf7, 0x01, 0xaa, 0x09], 5).is_err());
    }
}
