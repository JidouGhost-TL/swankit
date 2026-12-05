//! MSB-first bitstream 12-bit ring position / 4-bit length LZSS with 0-position EOF.
//!
//! Ring buffer: 4096 bytes zero-initialized, write cursor `bp` starts at `1`
//! (wraps modulo 4096 via `& 0x0FFF`).
//!
//! Bitstream is read MSB-first (bit 7 down to bit 0 per input byte):
//! - `1` bit: read 8-bit literal `b`, emit `b`, store `ring[bp] = b`, advance `bp`.
//! - `0` bit: read 12-bit ring position `rpos`:
//!   - `rpos == 0`: end of stream.
//!   - `rpos != 0`: read 4-bit length `len_raw`, `count = len_raw + 2` (`2..=17`);
//!     copy `count` bytes sequentially from `ring[rpos]`, updating `ring[bp]` and
//!     advancing both `rpos` and `bp` modulo 4096.
use crate::match_finder::HashChain;
use crate::{grow, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::RingBuffer;
use formatkit_core::{Error, MsbBitCursor, MsbBitWriter, Result};

#[inline]
fn read_bits(br: &mut MsbBitCursor<'_>, n: u32) -> Result<u32> {
    br.read(n).ok_or_else(|| Error::Truncated {
        offset: br.byte_extent(),
        needed: 1,
        available: 0,
    })
}

/// Decode a self-terminated 12-bit/4-bit MSB-first ring LZSS stream.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut br = MsbBitCursor::new(src);
    let mut ring = RingBuffer::<4096>::new(0, 1);
    let mut out = Vec::with_capacity(src.len().min(limit));

    loop {
        if read_bits(&mut br, 1)? == 1 {
            let b = read_bits(&mut br, 8)? as u8;
            grow(&out, 1, limit)?;
            out.push(b);
            ring.push(b);
        } else {
            let rpos = read_bits(&mut br, 12)? as usize;
            if rpos == 0 {
                break;
            }
            let count = (read_bits(&mut br, 4)? as usize) + 2;
            ring.copy_match(rpos, count, &mut out, limit)
                .map_err(|_| Error::ResourceLimit {
                    resource: "decoded bytes",
                    requested: out.len().saturating_add(count) as u64,
                    limit: limit as u64,
                })?;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: br.byte_extent(),
    })
}

/// Deterministic greedy encoder for the 12-bit/4-bit MSB-first ring LZSS format.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    grow(&[], src.len(), MAX_DECODED)?;
    let mut bw = MsbBitWriter::with_capacity(src.len());
    let mut chain = HashChain::new(4095);
    let mut bp = 1usize;
    let mut i = 0usize;

    while i < src.len() {
        let matched = chain.find_best_filtered(src, i, 2, 17, i.min(4095), |dist| {
            ((bp + 4096 - dist) & 0x0fff) != 0
        });

        if let Some((best_dist, best_len)) = matched {
            let best_pos = (bp + 4096 - best_dist) & 0x0fff;
            bw.write_bit(false);
            bw.write_bits(best_pos as u32, 12)?;
            bw.write_bits((best_len - 2) as u32, 4)?;
            chain.insert_range2(src, i, best_len);
            bp = (bp + best_len) & 0x0fff;
            i += best_len;
        } else {
            let b = src[i];
            bw.write_bit(true);
            bw.write_bits(u32::from(b), 8)?;
            chain.insert2(src, i);
            bp = (bp + 1) & 0x0fff;
            i += 1;
        }
    }

    // EOF marker: flag 0 + 12-bit position 0.
    bw.write_bit(false);
    bw.write_bits(0, 12)?;
    Ok(bw.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_literals_matches_overlap_and_empty() {
        for sample in [
            b"".as_slice(),
            b"A",
            b"AAAAAAAAAAAAAAAAAAAA",
            b"ABCDABCDABCD0123456789ABCDABCD",
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xff, 0xfe]);
            let dec = decode(&padded, 1024).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn rejects_truncation_and_output_limit() {
        let enc = encode(b"hello hello hello").unwrap();
        assert!(decode(&enc[..enc.len() - 1], 64).is_err());
        assert!(decode(&enc, 8).is_err());
        assert!(decode(&[], 64).is_err());
    }
}
