//! Arbitrary-alignment MSB-first bitstream 8-bit distance / 8-bit length LZ77 with 0-distance EOF.
//!
//! Bitstream is read MSB-first (bit 7 down to bit 0 per input byte):
//! - Flag bit `0`: read 8-bit literal `b` and emit it.
//! - Flag bit `1`: read 8-bit `dist`:
//!   - `dist == 0`: end of stream (stop immediately).
//!   - `dist != 0`: read 8-bit `raw_len`; `len = if raw_len == 0 { 256 } else { raw_len }`;
//!     copy `len` bytes byte-by-byte from `out.len() - dist` (overlap allowed).
use crate::match_finder::HashChain;
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, MsbBitCursor, MsbBitWriter, Result};

#[inline]
fn read_bits(br: &mut MsbBitCursor<'_>, n: u32) -> Result<u32> {
    br.read(n).ok_or_else(|| Error::Truncated {
        offset: br.byte_extent(),
        needed: 1,
        available: 0,
    })
}

/// Decode through the `dist == 0` EOF marker, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known bytes immediately before the destination (last 255 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(255)..];
    let limit = max_output.min(MAX_DECODED);
    let mut br = MsbBitCursor::new(src);
    let mut out = Vec::with_capacity(src.len().min(limit));

    loop {
        if read_bits(&mut br, 1)? == 0 {
            let b = read_bits(&mut br, 8)? as u8;
            grow(&out, 1, limit)?;
            out.push(b);
        } else {
            let dist = read_bits(&mut br, 8)? as usize;
            if dist == 0 {
                break;
            }
            let raw_len = read_bits(&mut br, 8)? as usize;
            let len = if raw_len == 0 { 256 } else { raw_len };
            copy_match(&mut out, history, dist, len, limit)?;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: br.byte_extent(),
    })
}

/// Deterministic greedy encoder emitting an MSB-first bitstream terminated by `1` + `0x00`.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut bw = MsbBitWriter::with_capacity(src.len());
    let mut chain = HashChain::new(255);
    let mut i = 0usize;

    while i < src.len() {
        // Literal costs 9 bits; match costs 17 bits, so any match >= 2 bytes saves bits.
        if let Some((dist, len)) = chain.find_best(src, i, 2, 256, i.min(255)) {
            bw.write_bit(true);
            bw.write_bits(dist as u32, 8)?;
            let raw_len = if len == 256 { 0u32 } else { len as u32 };
            bw.write_bits(raw_len, 8)?;
            chain.insert_range2(src, i, len);
            i += len;
        } else {
            bw.write_bit(false);
            bw.write_bits(u32::from(src[i]), 8)?;
            chain.insert2(src, i);
            i += 1;
        }
    }

    // EOF marker: flag 1 + 8-bit distance 0 (final partial byte zero-padded by finish()).
    bw.write_bit(true);
    bw.write_bits(0, 8)?;
    Ok(bw.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_literals_matches_and_length_256() {
        let long_run = vec![0x5a; 300];
        let mut max_dist_sample = (0u8..255).collect::<Vec<u8>>();
        max_dist_sample.extend_from_slice(&[0, 1, 2, 3, 4, 5]);
        for sample in [
            b"".as_slice(),
            b"A",
            b"ABABABABABABABAB",
            b"0123456789ABCDEF0123456789ABCDEF",
            &long_run,
            &max_dist_sample,
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xff, 0xee, 0xdd]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn raw_len_zero_decodes_as_256_bytes() {
        // Flag 0 + literal 0x42, flag 1 + dist 1 + raw_len 0 (256), flag 1 + dist 0 (EOF)
        let mut bw = MsbBitWriter::new();
        bw.write_bit(false);
        bw.write_bits(0x42, 8).unwrap();
        bw.write_bit(true);
        bw.write_bits(1, 8).unwrap();
        bw.write_bits(0, 8).unwrap();
        bw.write_bit(true);
        bw.write_bits(0, 8).unwrap();
        let stream = bw.finish();

        let dec = decode(&stream, 512).unwrap();
        assert_eq!(dec.bytes, vec![0x42; 257]);
        assert_eq!(dec.consumed, stream.len());
    }

    #[test]
    fn rejects_truncation_bad_distance_and_output_limit() {
        assert!(decode(&[], 64).is_err());
        let enc = encode(b"hello hello hello").unwrap();
        assert!(decode(&enc[..enc.len() - 1], 64).is_err());
        assert!(decode(&enc, 8).is_err());

        // Match with dist=1 at empty output
        let mut bw = MsbBitWriter::new();
        bw.write_bit(true);
        bw.write_bits(1, 8).unwrap();
        bw.write_bits(2, 8).unwrap();
        bw.write_bit(true);
        bw.write_bits(0, 8).unwrap();
        assert!(decode(&bw.finish(), 64).is_err());

        // History support
        let mut bw = MsbBitWriter::new();
        bw.write_bit(true);
        bw.write_bits(3, 8).unwrap();
        bw.write_bits(6, 8).unwrap();
        bw.write_bit(true);
        bw.write_bits(0, 8).unwrap();
        let dec = decode_with_history(&bw.finish(), b"ABC", 16).unwrap();
        assert_eq!(dec.bytes, b"ABCABC");
    }
}
