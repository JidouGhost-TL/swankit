//! 8-bit byte MSB-first bitstream LZSS with a 256-entry ring buffer.
//!
//! Framing:
//! - Little-endian `u16` declared decoded length in bytes.
//! - MSB-first bitstream:
//!   - Flag `1`: 8-bit literal byte.
//!   - Flag `0`: 8-bit ring index followed by 3-bit length code (`count = code + 3`, `3..=10` bytes).
//! - Ring buffer has 256 byte entries initialized to zero, with write cursor starting at `1`.
use crate::{grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, MsbBitCursor, MsbBitWriter, Reader, Result};

#[inline]
fn read_bits(br: &mut MsbBitCursor<'_>, n: u32) -> Result<u32> {
    br.read(n).ok_or_else(|| Error::Truncated {
        offset: br.byte_extent(),
        needed: 1,
        available: 0,
    })
}

/// Decode one byte-LZSS stream prefixed by its little-endian `u16` byte length.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let mut r = Reader::new(src);
    let out_len = usize::from(r.u16_le()?);
    let limit = max_output.min(MAX_DECODED);
    grow(&[], out_len, limit)?;
    if out_len == 0 {
        return Ok(DecodeOutcome {
            bytes: Vec::new(),
            consumed: 2,
        });
    }

    let mut br = MsbBitCursor::new(&src[2..]);
    let mut ring = [0u8; 256];
    let mut bp: usize = 1;
    let mut out = Vec::with_capacity(out_len);

    while out.len() < out_len {
        if read_bits(&mut br, 1)? == 1 {
            let b = read_bits(&mut br, 8)? as u8;
            ring[bp] = b;
            bp = (bp + 1) & 0xFF;
            out.push(b);
        } else {
            let mut pos = read_bits(&mut br, 8)? as usize;
            let count = (read_bits(&mut br, 3)? as usize) + 3;
            for _ in 0..count {
                let b = ring[pos];
                pos = (pos + 1) & 0xFF;
                ring[bp] = b;
                bp = (bp + 1) & 0xFF;
                if out.len() < out_len {
                    out.push(b);
                }
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: 2 + br.byte_extent(),
    })
}

/// Deterministic encoder for 8-bit byte MSB-bitstream 256-ring LZSS.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    if src.len() > u16::MAX as usize {
        return Err(Error::InvalidField {
            what: "byte LZSS output length exceeds u16",
            value: src.len() as u64,
        });
    }
    let mut out = (src.len() as u16).to_le_bytes().to_vec();
    if src.is_empty() {
        return Ok(out);
    }

    let mut ring = [0u8; 256];
    let mut bp: usize = 1;
    let mut bw = MsbBitWriter::new();
    let mut i = 0;

    while i < src.len() {
        let max_len = (src.len() - i).min(10);
        let mut best_len = 0usize;
        let mut best_pos = 0usize;

        if max_len >= 3 {
            for start in 0..256 {
                let mut sim_ring = ring;
                let mut sim_bp = bp;
                let mut sim_pos = start;
                let mut matched = 0;
                while matched < max_len {
                    let v = sim_ring[sim_pos];
                    if v != src[i + matched] {
                        break;
                    }
                    sim_pos = (sim_pos + 1) & 0xFF;
                    sim_ring[sim_bp] = v;
                    sim_bp = (sim_bp + 1) & 0xFF;
                    matched += 1;
                }
                if matched >= 3 && matched > best_len {
                    best_len = matched;
                    best_pos = start;
                    if best_len == max_len {
                        break;
                    }
                }
            }
        }

        if best_len >= 3 {
            bw.write_bit(false);
            bw.write_bits(best_pos as u32, 8)?;
            bw.write_bits((best_len - 3) as u32, 3)?;
            let mut pos = best_pos;
            for _ in 0..best_len {
                let v = ring[pos];
                pos = (pos + 1) & 0xFF;
                ring[bp] = v;
                bp = (bp + 1) & 0xFF;
            }
            i += best_len;
        } else {
            let b = src[i];
            bw.write_bit(true);
            bw.write_bits(u32::from(b), 8)?;
            ring[bp] = b;
            bp = (bp + 1) & 0xFF;
            i += 1;
        }
    }

    out.extend_from_slice(&bw.finish());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_patterns_and_zeros() {
        let cases: &[Vec<u8>] = &[
            vec![],
            vec![0x42],
            vec![0x00; 48],
            vec![0x5A; 96],
            (0..300).map(|i| ((i * 13 + 5) & 0xFF) as u8).collect(),
            b"XYZXYZXYZXYZXYZ1234567890".to_vec(),
        ];
        for src in cases {
            let enc = encode(src).unwrap();
            let dec = decode(&enc, src.len().max(1)).unwrap();
            assert_eq!(dec.bytes, *src);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn rejects_truncation_and_limits() {
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[1], 64).is_err());
        assert!(decode(&[4, 0], 64).is_err());
        let enc = encode(b"hello world").unwrap();
        assert!(decode(&enc, 4).is_err());
    }
}
