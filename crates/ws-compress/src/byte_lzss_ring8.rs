//! 8-bit byte MSB-first bitstream LZSS with a 256-entry ring buffer.
//!
//! Framing:
//! - Little-endian `u16` declared decoded length in bytes.
//! - MSB-first bitstream:
//!   - Flag `1`: 8-bit literal byte.
//!   - Flag `0`: 8-bit ring index followed by 3-bit length code (`count = code + 3`, `3..=10` bytes).
//! - Ring buffer has 256 byte entries initialized to zero, with write cursor starting at `1`.
use crate::{grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::RingBuffer;
use formatkit_core::{Error, MsbBitCursor, MsbBitWriter, Reader, Result};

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
    let mut ring = RingBuffer::<256>::new(0, 1);
    let mut out = Vec::with_capacity(out_len);

    while out.len() < out_len {
        if br.read_checked(1)? == 1 {
            let b = br.read_checked(8)? as u8;
            ring.push(b);
            out.push(b);
        } else {
            let pos = br.read_checked(8)? as usize;
            let count = ((br.read_checked(3)? as usize) + 3).min(out_len - out.len());
            let _ = ring.copy_match(pos, count, &mut out, out_len);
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

    let mut ring = RingBuffer::<256>::new(0, 1);
    let mut bw = MsbBitWriter::new();
    let mut i = 0;

    while i < src.len() {
        if let Some((best_pos, best_len)) = ring.find_longest_match(&src[i..], 3, 10) {
            bw.write_bit(false);
            bw.write_bits(best_pos as u32, 8)?;
            bw.write_bits((best_len - 3) as u32, 3)?;
            for &b in &src[i..i + best_len] {
                ring.push(b);
            }
            i += best_len;
        } else {
            let b = src[i];
            bw.write_bit(true);
            bw.write_bits(u32::from(b), 8)?;
            ring.push(b);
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
