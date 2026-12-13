//! Token-counted big-endian header LZSS with MSB-first 8-bit flags and
//! 2-byte/3-byte 11-bit direct-distance matches.
//!
//! Layout:
//! - 4-byte header: `u16_be reserved` (`0x0000`), `u16_be token_count`.
//! - Body: MSB-first 8-bit flag byte (`bit 7` first), up to 8 tokens per flag
//!   byte until `token_count` tokens have been decoded:
//!   - Flag bit `0`: copy 1 literal byte.
//!   - Flag bit `1`: read `ah`, `al`:
//!     - If `(ah & 0x80) == 0` (2-byte short match):
//!       - `len = (ah & 0x0F) + 3` (`3..=18`)
//!       - `dist = ((ah & 0x70) << 4) | al` (`1..=2047`)
//!     - If `(ah & 0x80) != 0` (3-byte extended match):
//!       - Read `b2`
//!       - `len = ((ah & 0x0F) | al) + 3` (`3..=258`)
//!       - `dist = ((ah & 0x70) << 4) | b2` (`1..=2047`)
//!     - Copy `len` bytes from `out[out.len() - dist]` (overlap-safe).
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::HashMatcher;
use formatkit_core::{Error, Reader, Result, Writer};

const MAX_DISTANCE: usize = 2047;
const MIN_MATCH: usize = 3;
const MAX_SHORT_MATCH: usize = 18;
const MAX_EXT_MATCH: usize = 258;

/// Decode a token-counted big-endian MSB-flag 11-bit direct-distance LZSS stream.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with an explicit pre-output history buffer.
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let reserved = r.u16_be()?;
    if reserved != 0 {
        return Err(Error::InvalidField {
            what: "lzss-token-be-msb11 reserved header",
            value: u64::from(reserved),
        });
    }
    let mut remaining = usize::from(r.u16_be()?);
    let mut out = Vec::new();

    while remaining > 0 {
        let mut flags = r.u8()?;
        for _ in 0..8 {
            if remaining == 0 {
                break;
            }
            let is_match = (flags & 0x80) != 0;
            flags <<= 1;
            if !is_match {
                let lit = r.u8()?;
                grow(&out, 1, limit)?;
                out.push(lit);
            } else {
                let ah = r.u8()?;
                let al = r.u8()?;
                let (len, dist) = if (ah & 0x80) == 0 {
                    let len = usize::from(ah & 0x0f) + MIN_MATCH;
                    let dist = (usize::from(ah & 0x70) << 4) | usize::from(al);
                    (len, dist)
                } else {
                    let b2 = r.u8()?;
                    let len = usize::from((ah & 0x0f) | al) + MIN_MATCH;
                    let dist = (usize::from(ah & 0x70) << 4) | usize::from(b2);
                    (len, dist)
                };
                copy_match(&mut out, history, dist, len, limit)?;
            }
            remaining -= 1;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Deterministic encoder for token-counted big-endian MSB-flag 11-bit LZSS.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;

    let mut body = Writer::new();
    let mut matcher = HashMatcher::new(MAX_DISTANCE);
    let mut token_count = 0usize;
    let mut pos = 0usize;

    while pos < src.len() {
        let mut flags = 0u8;
        let mut group = Vec::with_capacity(24);
        for bit in 0..8 {
            if pos >= src.len() {
                break;
            }
            if let Some((dist, len)) =
                matcher.find_longest_match(src, pos, 1, MIN_MATCH, MAX_EXT_MATCH)
            {
                flags |= 0x80 >> bit;
                let dist_hi = ((dist >> 4) & 0x70) as u8;
                let dist_lo = (dist & 0xff) as u8;
                if len <= MAX_SHORT_MATCH {
                    group.push(dist_hi | ((len - MIN_MATCH) as u8));
                    group.push(dist_lo);
                } else {
                    group.push(0x80 | dist_hi);
                    group.push((len - MIN_MATCH) as u8);
                    group.push(dist_lo);
                }
                pos += len;
            } else {
                group.push(src[pos]);
                pos += 1;
            }
            token_count += 1;
        }
        body.u8(flags);
        body.bytes(&group);
    }

    let token_u16 = u16::try_from(token_count).map_err(|_| Error::ResourceLimit {
        resource: "lzss-token-be-msb11 token_count",
        requested: token_count as u64,
        limit: u64::from(u16::MAX),
    })?;

    let mut out = Writer::new();
    out.u16_be(0);
    out.u16_be(token_u16);
    out.bytes(&body.into_vec());
    Ok(out.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_short_extended_and_overlapping_matches() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x12],
            b"hello world".to_vec(),
            vec![0xaa; 300],
            {
                let mut v = Vec::new();
                for i in 0..16u8 {
                    v.extend_from_slice(&[i, i.wrapping_mul(3), 0x00, 0xff]);
                }
                let snap = v.clone();
                v.extend_from_slice(&snap);
                v.extend_from_slice(&[0x55; 25]);
                v.extend_from_slice(&snap[..18]);
                v
            },
            {
                // Distance > 255 (11-bit distance up to 2047)
                let mut v = Vec::with_capacity(2200);
                for i in 0..1800usize {
                    v.push(((i * 37 + 11) & 0xff) as u8);
                }
                let pat = v[0..32].to_vec();
                v.extend_from_slice(&pat);
                v
            },
        ];

        for raw in cases {
            let enc = encode(&raw).unwrap();
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, raw);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn decodes_with_history_and_short_plus_extended_or_len() {
        // 2 tokens: flag byte 0xC0 (bits 7 and 6 set = 2 matches)
        // Match 1 (short): ah=0x01 (len=4, dist_hi=0), al=0x04 (dist=4) -> copies history[0..4]
        // Match 2 (extended): ah=0x82 (low4=2), al=0x04 -> len=((2|4)+3)=9, dist=4
        let stream = [0x00, 0x00, 0x00, 0x02, 0xc0, 0x01, 0x04, 0x82, 0x04, 0x04];
        let hist = [0x10, 0x20, 0x30, 0x40];
        let dec = decode_with_history(&stream, &hist, MAX_DECODED).unwrap();
        assert_eq!(
            dec.bytes,
            vec![0x10, 0x20, 0x30, 0x40, 0x10, 0x20, 0x30, 0x40, 0x10, 0x20, 0x30, 0x40, 0x10]
        );
        assert_eq!(dec.consumed, stream.len());
    }

    #[test]
    fn rejects_invalid_header_distance_zero_truncated_and_overflow() {
        assert!(matches!(decode(&[], 64), Err(Error::Truncated { .. })));
        // Non-zero reserved header
        assert!(matches!(
            decode(&[0x00, 0x01, 0x00, 0x00], 64),
            Err(Error::InvalidField { .. })
        ));
        // Distance 0
        assert!(matches!(
            decode(&[0x00, 0x00, 0x00, 0x01, 0x80, 0x00, 0x00], 64),
            Err(Error::InvalidField { .. })
        ));
        // Distance beyond history
        assert!(matches!(
            decode(&[0x00, 0x00, 0x00, 0x01, 0x80, 0x00, 0x01], 64),
            Err(Error::InvalidField { .. })
        ));
        // Truncated extended match
        assert!(matches!(
            decode(&[0x00, 0x00, 0x00, 0x02, 0x40, 0xaa, 0x80, 0x05], 64),
            Err(Error::Truncated { .. })
        ));
        // Output limit exceeded
        assert!(matches!(
            decode(&[0x00, 0x00, 0x00, 0x02, 0x40, 0xaa, 0x0f, 0x01], 8),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn hash_matcher_matches_linear_scan_bit_identically() {
        fn linear_find_best(src: &[u8], pos: usize) -> Option<(usize, usize)> {
            if pos == 0 || src.len() - pos < MIN_MATCH {
                return None;
            }
            let max_len = (src.len() - pos).min(MAX_EXT_MATCH);
            let max_dist = pos.min(MAX_DISTANCE);
            let mut best_len = MIN_MATCH - 1;
            let mut best_dist = 0usize;
            for dist in 1..=max_dist {
                let base = pos - dist;
                let mut len = 0usize;
                while len < max_len && src[base + len] == src[pos + len] {
                    len += 1;
                }
                if len > best_len {
                    best_len = len;
                    best_dist = dist;
                    if best_len == max_len {
                        break;
                    }
                }
            }
            (best_len >= MIN_MATCH).then_some((best_dist, best_len))
        }

        let mut corpus = vec![0xAAu8; 320];
        corpus.extend_from_slice(b"ABCDEABCDE_REPEAT_12345_ABCDEABCDE");
        for i in 0..2048usize {
            corpus.push(((i.wrapping_mul(29) ^ (i >> 3)) & 0x0f) as u8);
        }

        let mut oracle_out = Vec::new();
        let mut pos = 0usize;
        let mut token_count = 0u16;
        while pos < corpus.len() {
            let mut flags = 0u8;
            let mut group = Vec::new();
            for bit in 0..8 {
                if pos >= corpus.len() {
                    break;
                }
                if let Some((dist, len)) = linear_find_best(&corpus, pos) {
                    flags |= 0x80 >> bit;
                    let dist_hi = ((dist >> 4) & 0x70) as u8;
                    let dist_lo = (dist & 0xff) as u8;
                    if len <= MAX_SHORT_MATCH {
                        group.push(dist_hi | ((len - MIN_MATCH) as u8));
                        group.push(dist_lo);
                    } else {
                        group.push(0x80 | dist_hi);
                        group.push((len - MIN_MATCH) as u8);
                        group.push(dist_lo);
                    }
                    pos += len;
                } else {
                    group.push(corpus[pos]);
                    pos += 1;
                }
                token_count += 1;
            }
            oracle_out.push(flags);
            oracle_out.extend_from_slice(&group);
        }
        let mut expected = vec![0, 0, (token_count >> 8) as u8, token_count as u8];
        expected.extend_from_slice(&oracle_out);

        assert_eq!(encode(&corpus).unwrap(), expected);
    }
}
