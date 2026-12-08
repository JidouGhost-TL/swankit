//! Variable bit-split 8-bit token LZ77 with MSB-first flag groups and a 16-bit header.
//!
//! Stream layout:
//! - Header: 16-bit little-endian `hdr`:
//!   - `flag_groups = (hdr & 0x3FFF) + 1` (`1..=16384`)
//!   - `mode = (hdr >> 14) & 3` (`0..=3`)
//!   - `len_bits = 4 - mode` (`4, 3, 2, 1`), `dist_bits = 4 + mode` (`4, 5, 6, 7`)
//!   - `len_mask = (1 << len_bits) - 1`
//! - Repeat `flag_groups` times:
//!   - Read 1 flag byte `flags`, iterate bits `7` down to `0` (MSB-first):
//!     - Bit `0`: read 1 literal byte and emit it.
//!     - Bit `1`: read 1 match token byte `tok`:
//!       - `distance = (tok >> len_bits) + 1` (`1..=(1 << dist_bits)`)
//!       - `length = (tok & len_mask) + 1` (`1..=(1 << len_bits)`)
//!       - Copy `length` bytes byte-by-byte from `out.len() - distance` (overlap allowed).
//!   - On the final flag group, if `1 <= rem < 8` bytes remain in `src` after `flags`
//!     and all `8 - rem` unused low bits of `flags` are zero, only the top `rem`
//!     symbols are decoded.
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::find_longest_match;
use formatkit_core::{Error, Reader, Result, Writer};

/// Decode `flag_groups` MSB-first flag groups, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known bytes immediately before the destination (last 128 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(128)..];
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let hdr = r.u16_le()?;
    let flag_groups = usize::from(hdr & 0x3fff) + 1;
    let mode = ((hdr >> 14) & 3) as u8;
    let len_bits = 4 - mode;
    let len_mask = (1u8 << len_bits) - 1;

    let mut out = Vec::with_capacity((flag_groups * 8).min(limit));
    for g in 0..flag_groups {
        let flags = r.u8()?;
        let rem = src.len() - r.pos();
        let sym_count: u8 = if g + 1 == flag_groups && rem < 8 {
            if rem == 0 {
                return Err(Error::Truncated {
                    offset: r.pos(),
                    needed: 1,
                    available: 0,
                });
            }
            let unused_mask = (1u8 << (8 - rem)) - 1;
            if (flags & unused_mask) != 0 {
                return Err(Error::InvalidField {
                    what: "ws-lz77-var8-msb truncated final flag group has non-zero unused bits",
                    value: u64::from(flags),
                });
            }
            rem as u8
        } else {
            8
        };

        for bit_idx in 0..sym_count {
            let bit = 7 - bit_idx;
            if (flags & (1u8 << bit)) == 0 {
                let b = r.u8()?;
                grow(&out, 1, limit)?;
                out.push(b);
            } else {
                let tok = r.u8()?;
                let distance = usize::from(tok >> len_bits) + 1;
                let length = usize::from(tok & len_mask) + 1;
                copy_match(&mut out, history, distance, length, limit)?;
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

#[derive(Clone, Copy)]
enum Token {
    Lit(u8),
    Match {
        dist: usize,
        len: usize,
        start: usize,
    },
}

fn encode_mode(src: &[u8], mode: u8) -> Option<Vec<u8>> {
    let len_bits = 4 - mode;
    let max_len = 1usize << len_bits;
    let max_dist = 1usize << (4 + mode);

    let mut tokens = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some((best_dist, best_len)) = find_longest_match(src, i, 1, max_dist, 2, max_len) {
            tokens.push(Token::Match {
                dist: best_dist,
                len: best_len,
                start: i,
            });
            i += best_len;
        } else {
            tokens.push(Token::Lit(src[i]));
            i += 1;
        }
    }

    // Flag groups always contain exactly 8 symbols. If the token count is not a
    // multiple of 8, split existing matches into shorter matches + literals.
    let rem = tokens.len() % 8;
    if rem != 0 {
        let mut need = 8 - rem;
        if src.len() - tokens.len() < need {
            return None;
        }
        let mut adjusted = Vec::with_capacity(tokens.len() + need);
        for tok in tokens {
            match tok {
                Token::Lit(b) => adjusted.push(Token::Lit(b)),
                Token::Match { dist, len, start } if need > 0 && len >= 2 => {
                    let trim = need.min(len - 1);
                    let kept = len - trim;
                    if kept == 1 {
                        adjusted.push(Token::Lit(src[start]));
                    } else {
                        adjusted.push(Token::Match {
                            dist,
                            len: kept,
                            start,
                        });
                    }
                    for &b in &src[start + kept..start + len] {
                        adjusted.push(Token::Lit(b));
                    }
                    need -= trim;
                }
                other => adjusted.push(other),
            }
        }
        debug_assert_eq!(need, 0);
        tokens = adjusted;
    }

    let flag_groups = tokens.len() / 8;
    if flag_groups == 0 || flag_groups > 16384 {
        return None;
    }

    let mut w = Writer::new();
    let hdr = (u16::from(mode) << 14) | ((flag_groups - 1) as u16);
    w.u16_le(hdr);
    for chunk in tokens.chunks_exact(8) {
        let mut flags = 0u8;
        for (bit_idx, tok) in chunk.iter().enumerate() {
            if matches!(tok, Token::Match { .. }) {
                flags |= 0x80u8 >> bit_idx;
            }
        }
        w.u8(flags);
        for tok in chunk {
            match *tok {
                Token::Lit(b) => w.u8(b),
                Token::Match { dist, len, .. } => {
                    let byte = (((dist - 1) as u8) << len_bits) | ((len - 1) as u8);
                    w.u8(byte);
                }
            }
        }
    }
    Some(w.into_vec())
}

/// Deterministic encoder selecting the smallest valid mode (`0..=3`).
///
/// Requires at least 8 input bytes (one flag group always emits at least 8 bytes),
/// and inputs whose length is not a multiple of 8 require enough match savings to
/// align to whole 8-symbol flag groups.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    if src.len() < 8 {
        return Err(Error::InvalidField {
            what: "ws-lz77-var8-msb requires at least 8 input bytes",
            value: src.len() as u64,
        });
    }
    let mut best: Option<Vec<u8>> = None;
    for mode in 0..4u8 {
        if let Some(candidate) = encode_mode(src, mode) {
            if best.as_ref().is_none_or(|b| candidate.len() < b.len()) {
                best = Some(candidate);
            }
        }
    }
    best.ok_or(Error::InvalidField {
        what: "input cannot align to 8-symbol flag groups in ws-lz77-var8-msb",
        value: src.len() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_aligned_and_unaligned_compressible_inputs() {
        for sample in [
            b"ABCDEFGH".as_slice(),
            b"AAAAAAAAAAAAAAAAAAAAAAAA",
            b"AAAAAAAAAAAAAAAAAAAAAAAAA", // 25 bytes (unaligned, compressible)
            b"0123456789ABCDEF0123456789ABCDEF0123456789", // 42 bytes
            b"ABABABABABABABABABABABABAB", // 26 bytes
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn decodes_all_four_modes_explicitly() {
        for mode in 0..4u8 {
            let len_bits = 4 - mode;
            let max_len = 1usize << len_bits;
            let max_dist = 1usize << (4 + mode);
            // Build an input of length 256 with a match at max_dist of max_len.
            let mut data = vec![0u8; 256];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i * 7 + 3) & 0xff) as u8;
            }
            for k in 0..max_len {
                data[max_dist + k] = data[k];
            }
            let enc = encode_mode(&data, mode).unwrap();
            assert_eq!((u16::from_le_bytes([enc[0], enc[1]]) >> 14) as u8, mode);
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, data);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn rejects_short_unalignable_truncation_and_bad_distance() {
        assert!(encode(b"").is_err());
        assert!(encode(b"1234567").is_err());
        // 9 completely distinct bytes cannot fit in 8 or 16 symbols.
        assert!(encode(b"012345678").is_err());

        // Truncated header / non-final group / empty final group
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[0x00], 64).is_err());
        assert!(decode(&[0x00, 0x00, 0x00], 64).is_err());
        assert!(decode(&[0x01, 0x00, 0x00, 1, 2, 3], 64).is_err());
        // Match at position 0 (distance > out.len())
        assert!(decode(&[0x00, 0x00, 0x80, 0x00, 1, 2, 3, 4, 5, 6, 7], 64).is_err());
        // Output limit exceeded
        let enc = encode(b"AAAAAAAAAAAAAAAA").unwrap();
        assert!(decode(&enc, 8).is_err());
    }

    #[test]
    fn decodes_trimmed_final_flag_groups_and_rejects_nonzero_unused_bits() {
        for k in 1..=7usize {
            // 1 flag group, mode 0, all-literal trimmed final group of length k.
            let mut lit_stream = vec![0x00, 0x00, 0x00];
            for i in 0..k {
                lit_stream.push(0x10 + i as u8);
            }
            let dec = decode(&lit_stream, MAX_DECODED).unwrap();
            assert_eq!(dec.consumed, lit_stream.len());
            assert_eq!(
                dec.bytes,
                (0..k).map(|i| 0x10 + i as u8).collect::<Vec<_>>()
            );

            // Non-zero unused low bit in final flag byte must be rejected.
            let mut bad_stream = lit_stream.clone();
            bad_stream[2] = 1u8 << (7 - k); // highest unused bit
            assert!(decode(&bad_stream, MAX_DECODED).is_err());
            bad_stream[2] = 0x01; // lowest unused bit
            assert!(decode(&bad_stream, MAX_DECODED).is_err());
        }

        // Trimmed final group containing a literal followed by a match (k = 2, mode 0: dist=1, len=4).
        let stream = [0x00, 0x00, 0x40, 0x5a, 0x03];
        let dec = decode(&stream, MAX_DECODED).unwrap();
        assert_eq!(dec.consumed, stream.len());
        assert_eq!(dec.bytes, vec![0x5a; 5]);
    }
}
