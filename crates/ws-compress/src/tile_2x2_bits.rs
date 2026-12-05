//! 2-bit-opcode LSB-first bitstream codec for 2x2-pixel vertical pairs across
//! adjacent 4bpp packed tile rows.
//!
//! Stream layout:
//! - Bitstream: LSB-first bit order across consecutive little-endian 16-bit
//!   words (equivalent to LSB-first bit order across consecutive bytes).
//! - Header: 16-bit unsigned `word_count` (must be a multiple of 4; decoded
//!   byte length is `word_count * 2`, a multiple of 8 bytes).
//! - Output write layout: maintains a 16-bit register `prev` initialized to
//!   `0x0000` and byte cursor `dst = 0`. For each of `word_count` iterations:
//!   1. Read 2-bit opcode `op`:
//!      - `00` (`0`): 16-bit literal `prev = read_bits(16)`.
//!      - `01` (`1`): repeat previous `prev` unchanged.
//!      - `10` (`2`): 4-bit solid color fill `c = read_bits(4)`,
//!        `b = (c << 4) | c`, `prev = (b << 8) | b`.
//!      - `11` (`3`): 2-color 2x2 pattern: `colors = read_bits(8)` with
//!        `c0 = colors & 0x0f`, `c1 = colors >> 4`, followed by 4-bit `mask`
//!        selecting `c1` when bit `i` is set (`p0..p3` from bits `0..3`),
//!        forming `lo = p0 | (p1 << 4)`, `hi = p2 | (p3 << 4)`,
//!        `prev = (hi << 8) | lo`.
//!   2. Write `out[dst] = (prev >> 8) as u8` and `out[dst + 4] = prev as u8`.
//!   3. Advance `dst += 1`; if `(dst & 3) == 0`, advance `dst += 4`.
//! - Consumed byte length is `ceil(consumed_bits / 8)`; any unused high bits
//!   of the final byte are ignored on decode and zero-filled on encode.

use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Result};

struct LsbBitReader<'a> {
    src: &'a [u8],
    pos: usize,
    bit_buf: u8,
    bits_left: u8,
}

impl<'a> LsbBitReader<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            pos: 0,
            bit_buf: 0,
            bits_left: 0,
        }
    }

    #[inline]
    fn read_bit(&mut self) -> Result<u16> {
        if self.bits_left == 0 {
            if self.pos >= self.src.len() {
                return Err(Error::Truncated {
                    offset: self.pos,
                    needed: 1,
                    available: 0,
                });
            }
            self.bit_buf = self.src[self.pos];
            self.pos += 1;
            self.bits_left = 8;
        }
        let bit = u16::from(self.bit_buf & 1);
        self.bit_buf >>= 1;
        self.bits_left -= 1;
        Ok(bit)
    }

    #[inline]
    fn read_bits(&mut self, count: usize) -> Result<u16> {
        let mut val = 0u16;
        for shift in 0..count {
            val |= self.read_bit()? << shift;
        }
        Ok(val)
    }
}

struct LsbBitWriter {
    out: Vec<u8>,
    cur_byte: u8,
    nbits: u8,
}

impl LsbBitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            cur_byte: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u16, count: usize) {
        for shift in 0..count {
            let bit = ((val >> shift) & 1) as u8;
            self.cur_byte |= bit << self.nbits;
            self.nbits += 1;
            if self.nbits == 8 {
                self.out.push(self.cur_byte);
                self.cur_byte = 0;
                self.nbits = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.cur_byte);
        }
        self.out
    }
}

/// Decode a `ws-tile-2x2-bits` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut br = LsbBitReader::new(src);
    let word_count = usize::from(br.read_bits(16)?);
    if !word_count.is_multiple_of(4) {
        return Err(Error::InvalidField {
            what: "tile-2x2-bits word count must be a multiple of 4",
            value: word_count as u64,
        });
    }
    let out_len = word_count * 2;
    if out_len > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: out_len as u64,
            limit: limit as u64,
        });
    }

    let mut out = vec![0u8; out_len];
    let mut prev = 0u16;
    let mut dst = 0usize;

    for _ in 0..word_count {
        match br.read_bits(2)? {
            0 => {
                prev = br.read_bits(16)?;
            }
            1 => {}
            2 => {
                let c = br.read_bits(4)?;
                let b = (c << 4) | c;
                prev = (b << 8) | b;
            }
            3 => {
                let colors = br.read_bits(8)?;
                let c0 = colors & 0x0f;
                let c1 = colors >> 4;
                let mask = br.read_bits(4)?;
                let p0 = if (mask & 1) != 0 { c1 } else { c0 };
                let p1 = if (mask & 2) != 0 { c1 } else { c0 };
                let p2 = if (mask & 4) != 0 { c1 } else { c0 };
                let p3 = if (mask & 8) != 0 { c1 } else { c0 };
                let lo = p0 | (p1 << 4);
                let hi = p2 | (p3 << 4);
                prev = (hi << 8) | lo;
            }
            _ => unreachable!(),
        }
        out[dst] = (prev >> 8) as u8;
        out[dst + 4] = prev as u8;
        dst += 1;
        if (dst & 3) == 0 {
            dst += 4;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: br.pos,
    })
}

/// Decode with history (unused by this bitstream codec; delegates to [`decode`]).
pub fn decode_with_history(src: &[u8], _history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode(src, max_output)
}

/// Deterministic optimal encoder for `ws-tile-2x2-bits`.
///
/// Input length must be a multiple of 8 bytes and at most `65532 * 2 = 131_064` bytes.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if !src.len().is_multiple_of(8) {
        return Err(Error::InvalidField {
            what: "tile-2x2-bits input length must be a multiple of 8 bytes",
            value: src.len() as u64,
        });
    }
    let word_count = src.len() / 2;
    if word_count > usize::from(u16::MAX) {
        return Err(Error::ResourceLimit {
            resource: "decoded words",
            requested: word_count as u64,
            limit: u64::from(u16::MAX),
        });
    }

    let mut bw = LsbBitWriter::new();
    bw.write_bits(word_count as u16, 16);

    let mut prev = 0u16;
    let mut pos = 0usize;
    for _ in 0..word_count {
        let hi = src[pos];
        let lo = src[pos + 4];
        let w = (u16::from(hi) << 8) | u16::from(lo);
        pos += 1;
        if (pos & 3) == 0 {
            pos += 4;
        }

        if w == prev {
            bw.write_bits(1, 2);
        } else {
            let p = [lo & 0x0f, lo >> 4, hi & 0x0f, hi >> 4];
            let mut uniq = [0u8; 4];
            let mut n_uniq = 0usize;
            for nib in p {
                if !uniq[..n_uniq].contains(&nib) {
                    uniq[n_uniq] = nib;
                    n_uniq += 1;
                }
            }
            match n_uniq {
                1 => {
                    bw.write_bits(2, 2);
                    bw.write_bits(u16::from(p[0]), 4);
                }
                2 => {
                    let c0 = uniq[0];
                    let c1 = uniq[1];
                    let mask = u16::from(p[0] == c1)
                        | (u16::from(p[1] == c1) << 1)
                        | (u16::from(p[2] == c1) << 2)
                        | (u16::from(p[3] == c1) << 3);
                    bw.write_bits(3, 2);
                    bw.write_bits(u16::from(c0) | (u16::from(c1) << 4), 8);
                    bw.write_bits(mask, 4);
                }
                _ => {
                    bw.write_bits(0, 2);
                    bw.write_bits(w, 16);
                }
            }
            prev = w;
        }
    }

    Ok(bw.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_all_opcodes_and_multi_tile_patterns() {
        // 8 bytes exercising all 4 opcodes:
        // word 0: hi=0x00, lo=0x00 -> repeat initial prev=0x0000 (op 1)
        // word 1: hi=0x77, lo=0x77 -> solid fill c=7 (op 2)
        // word 2: hi=0x35, lo=0x53 -> 2-color pattern {3, 5} (op 3)
        // word 3: hi=0x12, lo=0x34 -> 4-color literal (op 0)
        let mixed_8 = [0x00, 0x77, 0x35, 0x12, 0x00, 0x77, 0x53, 0x34];
        let zeros_32 = [0x00u8; 32];
        let ones_32 = [0xffu8; 32];
        let ramp_64: Vec<u8> = (0u8..64).collect();

        for sample in [
            b"".as_slice(),
            &mixed_8,
            &zeros_32,
            &ones_32,
            &ramp_64,
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }
    }

    #[test]
    fn rejects_misaligned_word_count_truncation_and_limits() {
        // Short header
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[0x04], 64).is_err());
        // Word count not multiple of 4
        assert!(decode(&[0x01, 0x00, 0x55], 64).is_err());
        assert!(decode(&[0x06, 0x00, 0x55, 0x55], 64).is_err());
        // Truncated bitstream
        assert!(decode(&[0x04, 0x00], 64).is_err());
        // Output limit exceeded
        let enc = encode(&[0x33u8; 32]).unwrap();
        assert!(decode(&enc, 16).is_err());
        // Unaligned encode input
        assert!(encode(&[0x00; 7]).is_err());
        assert!(encode(&[0x00; 9]).is_err());
    }
}
