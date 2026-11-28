//! 4-mode byte-command RLE/LZ stream.
//!
//! Each command byte `c` selects one of four modes via its top two bits (`c >> 6`)
//! with `count = c & 0x3f` (`1..=63`; zero count is invalid):
//! - `0x01..=0x3f`: copy `count` literal bytes.
//! - `0x41..=0x7f`: repeat the next byte `count` times.
//! - `0x81..=0xbf`: LZ back-reference of `count` bytes with 1-byte distance `u8 + 1` (`1..=256`).
//! - `0xc1..=0xff`: LZ back-reference of `count` bytes with 2-byte LE distance `u16_le + 1` (`1..=65536`).
//!
//! Stream extent is supplied by the enclosing carrier.
use crate::match_finder::HashChain;
use crate::{copy_match, grow, DecodeOutcome, MAX_STREAM_DECODED};
use formatkit_core::{Error, Reader, Result};

const MAX_CMD_COUNT: usize = 63;

/// Decode a carrier-bounded 4-mode byte-command RLE/LZ stream.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_STREAM_DECODED);
    let mut r = Reader::new(src);
    let mut out = Vec::with_capacity(src.len().min(limit));

    while r.remaining() > 0 {
        let cmd = r.u8()?;
        let mode = cmd >> 6;
        let count = usize::from(cmd & 0x3f);
        if count == 0 {
            return Err(Error::InvalidField {
                what: "rle-lz4-cmd zero-count command",
                value: u64::from(cmd),
            });
        }
        match mode {
            0 => {
                grow(&out, count, limit)?;
                out.extend_from_slice(r.bytes(count)?);
            }
            1 => {
                let fill = r.u8()?;
                grow(&out, count, limit)?;
                out.resize(out.len() + count, fill);
            }
            2 => {
                let dist = usize::from(r.u8()?) + 1;
                copy_match(&mut out, &[], dist, count, limit)?;
            }
            3 => {
                let dist = usize::from(r.u16_le()?) + 1;
                copy_match(&mut out, &[], dist, count, limit)?;
            }
            _ => unreachable!(),
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Deterministic encoder for 4-mode byte-command RLE/LZ streams.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    grow(&[], src.len(), MAX_STREAM_DECODED)?;
    let mut out = Vec::with_capacity(src.len());
    let mut chain = HashChain::new(4096);
    let mut pos = 0usize;
    let mut lit_start = 0usize;

    let flush_literals = |out: &mut Vec<u8>, src: &[u8], start: usize, end: usize| {
        let mut p = start;
        while p < end {
            let chunk = (end - p).min(MAX_CMD_COUNT);
            out.push(chunk as u8);
            out.extend_from_slice(&src[p..p + chunk]);
            p += chunk;
        }
    };

    while pos < src.len() {
        // 1. Check byte RLE run
        let mut rle = 1usize;
        while pos + rle < src.len() && rle < MAX_CMD_COUNT && src[pos + rle] == src[pos] {
            rle += 1;
        }

        // 2. Check LZ back-reference (prefer 1-byte dist if tied; far must beat near by >= 2)
        let max_len = (src.len() - pos).min(MAX_CMD_COUNT);
        let max_dist = pos.min(4096);
        let mut best_near_len = 0usize;
        let mut best_near_dist = 0usize;
        let mut best_far_len = 0usize;
        let mut best_far_dist = 0usize;

        if max_len >= 3 && max_dist >= 1 {
            chain.for_each_candidate3(src, pos, max_dist, |cand| {
                if src[cand] == src[pos] && src[cand + 1] == src[pos + 1] && src[cand + 2] == src[pos + 2] {
                    let mut l = 3usize;
                    while l < max_len && src[cand + l] == src[pos + l] {
                        l += 1;
                    }
                    let dist = pos - cand;
                    if dist <= 256 {
                        if l > best_near_len {
                            best_near_len = l;
                            best_near_dist = dist;
                            if best_near_len == max_len {
                                return false;
                            }
                        }
                    } else if l >= 4 && l > best_far_len {
                        best_far_len = l;
                        best_far_dist = dist;
                    }
                }
                true
            });
        }

        let (best_len, best_dist) = if best_far_len >= 4 && best_far_len > best_near_len + 1 {
            (best_far_len, best_far_dist)
        } else {
            (best_near_len, best_near_dist)
        };

        if rle >= 3 && rle >= best_len {
            flush_literals(&mut out, src, lit_start, pos);
            out.push(0x40 | (rle as u8));
            out.push(src[pos]);
            chain.insert_range3(src, pos, rle);
            pos += rle;
            lit_start = pos;
        } else if best_len >= 3 && (best_dist <= 256 || best_len >= 4) {
            flush_literals(&mut out, src, lit_start, pos);
            if best_dist <= 256 {
                out.push(0x80 | (best_len as u8));
                out.push((best_dist - 1) as u8);
            } else {
                out.push(0xc0 | (best_len as u8));
                out.extend_from_slice(&((best_dist - 1) as u16).to_le_bytes());
            }
            chain.insert_range3(src, pos, best_len);
            pos += best_len;
            lit_start = pos;
        } else {
            chain.insert3(src, pos);
            pos += 1;
        }
    }
    flush_literals(&mut out, src, lit_start, pos);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_all_four_modes_and_round_trips() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"HEADER_0123456789");
        payload.extend_from_slice(&[0x77; 20]);
        payload.extend_from_slice(b"HEADER_0123456789");
        payload.extend(0u8..=255u8);
        payload.extend_from_slice(&[0xaa; 30]);
        payload.extend_from_slice(b"HEADER_0123456789");

        let enc = encode(&payload).unwrap();
        assert!(enc.len() < payload.len());
        let dec = decode(&enc, payload.len()).unwrap();
        assert_eq!(dec.bytes, payload);
        assert_eq!(dec.consumed, enc.len());
    }

    #[test]
    fn rejects_zero_count_and_oob_distance() {
        for bad in [0x00u8, 0x40, 0x80, 0xc0] {
            assert!(matches!(
                decode(&[bad], 64),
                Err(Error::InvalidField { .. })
            ));
        }
        // LZ1 distance > output
        assert!(matches!(
            decode(&[0x83, 0x00], 64),
            Err(Error::InvalidField { .. })
        ));
        // LZ2 distance > output
        assert!(matches!(
            decode(&[0x02, 0x11, 0x22, 0xc3, 0x05, 0x00], 64),
            Err(Error::InvalidField { .. })
        ));
        // Truncated literal
        assert!(matches!(
            decode(&[0x05, 0x01, 0x02], 64),
            Err(Error::Truncated { .. })
        ));
        // max_output cap rejected
        let enc = encode(b"AAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        assert!(matches!(
            decode(&enc, 8),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn encodes_large_incompressible_stream_without_quadratic_stall() {
        let mut x = 0x1234_5678u32;
        let raw: Vec<u8> = (0..131_072)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        let enc = encode(&raw).unwrap();
        let dec = decode(&enc, raw.len()).unwrap();
        assert_eq!(dec.bytes, raw);
        assert_eq!(dec.consumed, enc.len());
    }
}
