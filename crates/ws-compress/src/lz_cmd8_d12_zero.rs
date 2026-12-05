//! Headerless, zero-terminated byte-command LZ77 with 12-bit backward distances.
//!
//! Token table:
//! - `0x00`: end of stream (trailing carrier bytes are left unconsumed).
//! - `0x01..=0x7F`: literal run of `b0` bytes (`1..=127`).
//! - `0x90..=0xFF` (2 bytes `b0, b1`): short match,
//!   `dist = ((b0 & 0x0F) << 8) | b1` (`1..=4095`),
//!   `len = ((b0 >> 4) & 7) + 2` (`3..=9`).
//! - `0x80..=0x8F` (3 bytes `b0, b1, b2`): long match,
//!   `dist = ((b0 & 0x0F) << 8) | b1` (`1..=4095`),
//!   `len = b2 + 10` (`10..=265`).
//!
//! Matches copy byte-by-byte from `out.len() - dist`, permitting overlapping
//! runs when `dist < len`. `dist == 0` or `dist > out.len() + history.len()`
//! is rejected.
use crate::match_finder::HashChain;
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result, Writer};

const MAX_LIT_RUN: usize = 127;
const MIN_MATCH: usize = 3;
const MAX_SHORT_MATCH: usize = 9;
const MAX_MATCH: usize = 265;
const MAX_DIST: usize = 4095;

/// Decode a `ws-lz-cmd8-d12-zero` stream through the `0x00` terminator,
/// leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known bytes immediately before the destination (last 4095 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(MAX_DIST)..];
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let mut out = Vec::new();

    loop {
        let cmd = r.u8()?;
        if cmd == 0 {
            return Ok(DecodeOutcome {
                bytes: out,
                consumed: r.pos(),
            });
        }
        if (cmd & 0x80) == 0 {
            let count = usize::from(cmd);
            let lits = r.bytes(count)?;
            grow(&out, count, limit)?;
            out.extend_from_slice(lits);
        } else {
            let b1 = r.u8()?;
            let dist = (usize::from(cmd & 0x0f) << 8) | usize::from(b1);
            let len = if (cmd & 0x70) == 0 {
                usize::from(r.u8()?) + 10
            } else {
                usize::from((cmd >> 4) & 7) + 2
            };
            if dist == 0 {
                return Err(Error::InvalidField {
                    what: "back-reference distance",
                    value: 0,
                });
            }
            copy_match(&mut out, history, dist, len, limit)?;
        }
    }
}

fn flush_literals(w: &mut Writer, src: &[u8], mut start: usize, end: usize) {
    while start < end {
        let chunk = (end - start).min(MAX_LIT_RUN);
        w.u8(chunk as u8);
        w.bytes(&src[start..start + chunk]);
        start += chunk;
    }
}

/// Deterministic greedy encoder emitting a `0x00`-terminated byte-command LZ77 stream.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut w = Writer::new();
    let mut chain = HashChain::new(MAX_DIST);
    let mut i = 0usize;
    let mut lit_start = 0usize;

    while i < src.len() {
        let max_len = (src.len() - i).min(MAX_MATCH);
        let (mut best_dist, mut best_len) = chain
            .find_best(src, i, MIN_MATCH, MAX_MATCH, i.min(MAX_DIST))
            .unwrap_or((0, 0));

        // Explicitly check short-period RLE distances (1 and 2) in case hash chains are crowded.
        if best_len < max_len {
            for d in [1usize, 2usize] {
                if i >= d {
                    let mut mlen = 0usize;
                    while mlen < max_len && src[i - d + mlen] == src[i + mlen] {
                        mlen += 1;
                    }
                    if mlen > best_len {
                        best_len = mlen;
                        best_dist = d;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
            }
        }

        if best_len >= MIN_MATCH {
            flush_literals(&mut w, src, lit_start, i);
            let dist_hi = ((best_dist >> 8) & 0x0f) as u8;
            let dist_lo = (best_dist & 0xff) as u8;
            if best_len <= MAX_SHORT_MATCH {
                let b0 = 0x80 | (((best_len - 2) as u8) << 4) | dist_hi;
                w.u8(b0);
                w.u8(dist_lo);
            } else {
                let b0 = 0x80 | dist_hi;
                let b2 = (best_len - 10) as u8;
                w.u8(b0);
                w.u8(dist_lo);
                w.u8(b2);
            }
            chain.insert_range3(src, i, best_len);
            i += best_len;
            lit_start = i;
        } else {
            chain.insert3(src, i);
            i += 1;
        }
    }

    flush_literals(&mut w, src, lit_start, src.len());
    w.u8(0x00);
    Ok(w.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_literals_short_long_rle_and_max_distance() {
        let rle = vec![0x5a; 600];
        let mut max_dist_sample = vec![0u8; MAX_DIST + 16];
        for (i, b) in max_dist_sample[..MAX_DIST].iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37)) ^ (i >> 5)) as u8;
        }
        let head = max_dist_sample[..16].to_vec();
        max_dist_sample[MAX_DIST..].copy_from_slice(&head);

        for sample in [
            b"".as_slice(),
            b"A",
            b"ABCDEFG",
            b"ABABABABABABABABABAB",
            b"0123456789ABCDEF0123456789ABCDEF",
            &rle,
            &max_dist_sample,
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xff, 0xee, 0xdd, 0xcc]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn decodes_short_long_overlapping_and_history_matches() {
        // Literal 'X', short match len=3 dist=1 (b0 = 0x90, b1 = 0x01),
        // long match len=265 dist=1 (b0 = 0x80, b1 = 0x01, b2 = 0xFF), EOF 0x00.
        let stream = [0x01, b'X', 0x90, 0x01, 0x80, 0x01, 0xff, 0x00, 0xaa];
        let dec = decode(&stream, 512).unwrap();
        assert_eq!(dec.bytes, vec![b'X'; 1 + 3 + 265]);
        assert_eq!(dec.consumed, 8);

        // Short match max len=9: b0 = 0xF0 | 0x00, b1 = 0x02 (dist=2, len=9)
        let stream2 = [0x02, b'A', b'B', 0xf0, 0x02, 0x00];
        let dec2 = decode(&stream2, 32).unwrap();
        assert_eq!(dec2.bytes, b"ABABABABABA");
        assert_eq!(dec2.consumed, 6);

        // History match at max distance 4095: b0 = 0x9F (len=3, dist_hi=0xF), b1 = 0xFF.
        let mut history = vec![0u8; MAX_DIST];
        history[0..3].copy_from_slice(b"WSC");
        let dec3 = decode_with_history(&[0x9f, 0xff, 0x00], &history, 16).unwrap();
        assert_eq!(dec3.bytes, b"WSC");
        assert_eq!(dec3.consumed, 3);
    }

    #[test]
    fn rejects_truncation_zero_distance_bad_distance_and_overflow() {
        // Empty / missing terminator
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[0x01, b'A'], 64).is_err());
        // Truncated literal
        assert!(decode(&[0x03, b'A', b'B'], 64).is_err());
        // Truncated short match / long match
        assert!(decode(&[0x01, b'A', 0x90], 64).is_err());
        assert!(decode(&[0x01, b'A', 0x80, 0x01], 64).is_err());
        // dist == 0
        assert!(decode(&[0x01, b'A', 0x90, 0x00, 0x00], 64).is_err());
        assert!(decode(&[0x01, b'A', 0x80, 0x00, 0x00, 0x00], 64).is_err());
        // dist > out.len()
        assert!(decode(&[0x01, b'A', 0x90, 0x02, 0x00], 64).is_err());
        // Output limit exceeded
        assert!(decode(&[0x01, b'A', 0x80, 0x01, 0x00, 0x00], 10).is_err());
        assert!(decode(&[0x04, 1, 2, 3, 4, 0x00], 3).is_err());
        // Input size > MAX_DECODED
        assert!(encode(&vec![0u8; MAX_DECODED + 1]).is_err());
    }
}
