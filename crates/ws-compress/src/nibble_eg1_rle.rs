//! 4-bit nibble Exp-Golomb(1) RLE with leading `u16_le` decoded byte length.
//!
//! Stream layout:
//! - Header: `u16_le out_len` (exact decoded byte count, `0..=65535`).
//! - Bitstream: MSB-first within each byte, consumed lazily on demand.
//! - Each run token:
//!   1. `4` bits MSB-first -> `nibble` (`0..=15`).
//!   2. Inverted unary prefix: `k - 1` consecutive `1` bits followed by a `0` bit
//!      (`0` -> `k = 1`, `10` -> `k = 2`, `110` -> `k = 3`, ..., `k <= 16`).
//!   3. `k` bits MSB-first -> unsigned `suffix` (`0..<(1 << k)`).
//!   4. `run_len = (1 << k) - 1 + suffix` (in nibbles, `>= 1`).
//! - Output nibbles are packed high-nibble first (`(n0 << 4) | n1`).
//! - Decoding stops immediately when `out.len() == out_len`; any remaining
//!   iterations of the final run and any remaining pad bits in the final input
//!   byte are ignored, and trailing carrier bytes after the last consumed input
//!   byte are left unconsumed.
use crate::{DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result};

const MAX_UNARY_K: usize = 16;

struct MsbBitReader<'a> {
    src: &'a [u8],
    pos: usize,
    bit_buf: u8,
    bit_mask: u8,
}

impl<'a> MsbBitReader<'a> {
    fn new(src: &'a [u8], start: usize) -> Self {
        Self {
            src,
            pos: start,
            bit_buf: 0,
            bit_mask: 0,
        }
    }

    #[inline]
    fn get_bit(&mut self) -> Result<u8> {
        if self.bit_mask == 0 {
            if self.pos >= self.src.len() {
                return Err(Error::Truncated {
                    offset: self.pos,
                    needed: 1,
                    available: 0,
                });
            }
            self.bit_buf = self.src[self.pos];
            self.pos += 1;
            self.bit_mask = 0x80;
        }
        let bit = u8::from((self.bit_buf & self.bit_mask) != 0);
        self.bit_mask >>= 1;
        Ok(bit)
    }

    #[inline]
    fn get_bits(&mut self, count: usize) -> Result<usize> {
        let mut val = 0usize;
        for _ in 0..count {
            val = (val << 1) | usize::from(self.get_bit()?);
        }
        Ok(val)
    }
}

struct MsbBitWriter {
    out: Vec<u8>,
    cur_byte: u8,
    nbits: u8,
}

impl MsbBitWriter {
    fn new(header_len: u16) -> Self {
        let mut out = Vec::new();
        out.extend_from_slice(&header_len.to_le_bytes());
        Self {
            out,
            cur_byte: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn put_bit(&mut self, bit: u8) {
        self.cur_byte = (self.cur_byte << 1) | (bit & 1);
        self.nbits += 1;
        if self.nbits == 8 {
            self.out.push(self.cur_byte);
            self.cur_byte = 0;
            self.nbits = 0;
        }
    }

    #[inline]
    fn put_bits(&mut self, val: usize, width: usize) {
        for sh in (0..width).rev() {
            self.put_bit(((val >> sh) & 1) as u8);
        }
    }

    fn emit_run(&mut self, nib: u8, run_len: usize) {
        self.put_bits(usize::from(nib), 4);
        // k >= 1 such that (2^k - 1) <= run_len <= (2^(k+1) - 2)
        let k = (usize::BITS - (run_len + 1).leading_zeros()) as usize - 1;
        let suffix = run_len - ((1usize << k) - 1);
        for _ in 0..(k - 1) {
            self.put_bit(1);
        }
        self.put_bit(0);
        self.put_bits(suffix, k);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.cur_byte << (8 - self.nbits));
        }
        self.out
    }
}

/// Decode a `ws-nibble-eg1-rle` stream, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut hdr = Reader::new(src);
    let out_len = usize::from(hdr.u16_le()?);
    if out_len > limit {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: out_len as u64,
            limit: limit as u64,
        });
    }

    let mut br = MsbBitReader::new(src, hdr.pos());
    let mut out = Vec::with_capacity(out_len);
    let mut high = true;
    let mut cur_byte = 0u8;

    while out.len() < out_len {
        let nib = br.get_bits(4)? as u8;
        let mut k = 0usize;
        loop {
            k += 1;
            if k > MAX_UNARY_K {
                return Err(Error::Malformed(
                    "exp-golomb unary prefix exceeds 16 bits".into(),
                ));
            }
            if br.get_bit()? == 0 {
                break;
            }
        }
        let suffix = br.get_bits(k)?;
        let run_len = ((1usize << k) - 1) + suffix;
        for _ in 0..run_len {
            if high {
                cur_byte = nib << 4;
                high = false;
            } else {
                out.push(cur_byte | nib);
                high = true;
                if out.len() >= out_len {
                    break;
                }
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: br.pos,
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

/// Deterministic greedy maximal-run encoder for `ws-nibble-eg1-rle`.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() > usize::from(u16::MAX) {
        return Err(Error::ResourceLimit {
            resource: "decoded bytes",
            requested: src.len() as u64,
            limit: u64::from(u16::MAX),
        });
    }

    let mut bw = MsbBitWriter::new(src.len() as u16);
    let mut cur_nib: Option<u8> = None;
    let mut run_len = 0usize;

    for &byte in src {
        for nib in [(byte >> 4) & 0x0f, byte & 0x0f] {
            if cur_nib == Some(nib) {
                run_len += 1;
            } else {
                if let Some(prev) = cur_nib {
                    bw.emit_run(prev, run_len);
                }
                cur_nib = Some(nib);
                run_len = 1;
            }
        }
    }
    if let Some(prev) = cur_nib {
        bw.emit_run(prev, run_len);
    }

    Ok(bw.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_single_odd_runs_and_patterns() {
        let zeroes = vec![0x00u8; 512];
        let ones = vec![0xffu8; 512];
        let nib_alt: Vec<u8> = (0..256)
            .map(|i| if i % 2 == 0 { 0x12 } else { 0x34 })
            .collect();
        let long_run = vec![0x77u8; 1024];

        for sample in [
            b"".as_slice(),
            &[0x00],
            &[0xab],
            &[0x11, 0x22, 0x33],
            &[0x12, 0x22, 0x23, 0x33, 0x33],
            &zeroes,
            &ones,
            &nib_alt,
            &long_run,
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xff, 0xee, 0xdd, 0xcc]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&padded, b"ignored", MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }
    }

    #[test]
    fn exact_bitstream_encoding_and_early_stop_on_final_run() {
        // 1 byte = 0xA5 -> nibbles [0xA (run=1: k=1, '0'+'0'), 0x5 (run=1: k=1, '0'+'0')]
        // Bits: 1010 00 0101 00 (+ 4 zero pad bits) = 0xA1, 0x40
        let enc = encode(&[0xa5]).unwrap();
        assert_eq!(enc, vec![0x01, 0x00, 0xa1, 0x40]);
        let dec = decode(&enc, 16).unwrap();
        assert_eq!(dec.bytes, &[0xa5]);
        assert_eq!(dec.consumed, 4);

        // Final run longer than remaining output nibbles stops immediately at out_len.
        // out_len = 1, single run of nibble 0xF with run_len = 6 (k=2, '10'+'11') -> 1111 10 11 = 0xFB.
        let over_run = [0x01, 0x00, 0xfb, 0x99];
        let dec2 = decode(&over_run, 16).unwrap();
        assert_eq!(dec2.bytes, &[0xff]);
        assert_eq!(dec2.consumed, 3);
    }

    #[test]
    fn rejects_truncation_unary_overflow_and_limits() {
        // Short header
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[0x01], 64).is_err());
        // Truncated bitstream
        assert!(decode(&[0x01, 0x00], 64).is_err());
        assert!(decode(&[0x04, 0x00, 0x00], 64).is_err());
        // Unary prefix overflow (>16 consecutive 1-bits after 4-bit nibble)
        assert!(decode(&[0x01, 0x00, 0x0f, 0xff, 0xff, 0xff], 64).is_err());
        // Output limit exceeded
        let enc = encode(&[0x55; 16]).unwrap();
        assert!(decode(&enc, 8).is_err());
        // Input > u16::MAX
        assert!(encode(&vec![0u8; usize::from(u16::MAX) + 1]).is_err());
    }
}
