//! 1-byte-token 4-bit ring-index / 4-bit length LSB-flag LZSS stream.
//!
//! Stream layout:
//! - Repeating 9-byte groups (final group may be truncated):
//!   - Byte `0`: `flags: u8`, scanned LSB-first (`bit = 0..8`).
//!   - For each bit `b` in `0..8`:
//!     - `(flags >> b) & 1 == 1`: read 1 literal byte `v`, emit `v`, and write
//!       `ring[rpos] = v; rpos = (rpos + 1) & 0x0F`.
//!     - `(flags >> b) & 1 == 0`: read 1 token byte `tok`:
//!       - `idx = (tok >> 4) & 0x0F` (absolute starting index in the 16-byte ring buffer)
//!       - `length = (tok & 0x0F) + 1` (`1..=16` bytes)
//!       - For `k` in `0..length`: read `v = ring[(idx + k) & 0x0F]`, emit `v`,
//!         and write `ring[rpos] = v; rpos = (rpos + 1) & 0x0F` (supporting
//!         self-overlapping RLE copies when `idx` catches up to `rpos`).
//! - Ring buffer is 16 bytes, zero-initialized, with write cursor `rpos = 0`.
//! - Stream extent is supplied by the enclosing carrier (either an explicit
//!   `decoded_length` or the carrier slice boundary).
use crate::{grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{u8_at, Error, Result};

const RING_SIZE: usize = 16;
const RING_MASK: usize = RING_SIZE - 1;

/// Decode a `ws-lzss-ring16` stream with an initially zeroed 16-byte ring buffer.
pub fn decode(
    src: &[u8],
    decoded_length: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], decoded_length, max_output)
}

/// Decode a `ws-lzss-ring16` stream after pre-seeding the 16-byte ring buffer
/// with `history` bytes in streaming order.
pub fn decode_with_history(
    src: &[u8],
    history: &[u8],
    decoded_length: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    if let Some(expected) = decoded_length {
        grow(&[], expected, limit)?;
        if expected == 0 {
            return Ok(DecodeOutcome {
                bytes: Vec::new(),
                consumed: 0,
            });
        }
    }

    let mut ring = [0u8; RING_SIZE];
    let mut rpos = 0usize;
    for &b in history {
        ring[rpos] = b;
        rpos = (rpos + 1) & RING_MASK;
    }

    let mut out = Vec::with_capacity(decoded_length.unwrap_or(0).min(limit));
    let mut pos = 0usize;
    let mut flags: u16 = 0;

    loop {
        if let Some(expected) = decoded_length {
            if out.len() == expected {
                break;
            }
        } else if pos == src.len() {
            break;
        }

        flags >>= 1;
        if (flags & 0x0100) == 0 {
            let b = u8_at(src, pos)?;
            pos += 1;
            flags = u16::from(b) | 0xFF00;
        }

        if (flags & 1) == 1 {
            let b = u8_at(src, pos)?;
            pos += 1;
            grow(&out, 1, limit)?;
            out.push(b);
            ring[rpos] = b;
            rpos = (rpos + 1) & RING_MASK;
        } else {
            let tok = u8_at(src, pos)?;
            pos += 1;
            let idx = usize::from(tok >> 4);
            let cnt = usize::from(tok & 0x0F) + 1;
            if let Some(expected) = decoded_length {
                if out.len() + cnt > expected {
                    return Err(Error::Malformed(format!(
                        "lzss-ring16 match overshoots declared length {expected}"
                    )));
                }
            }
            grow(&out, cnt, limit)?;
            for k in 0..cnt {
                let b = ring[(idx + k) & RING_MASK];
                out.push(b);
                ring[rpos] = b;
                rpos = (rpos + 1) & RING_MASK;
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: pos,
    })
}

/// Deterministic greedy encoder for `ws-lzss-ring16`.
///
/// Simulates the 16-byte ring buffer (including self-overlapping RLE copies)
/// and selects the longest match of length `2..=16`, breaking ties by smallest
/// starting ring index.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut ring = [0u8; RING_SIZE];
    let mut rpos = 0usize;
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0usize;

    while i < src.len() {
        let flag_pos = out.len();
        out.push(0);
        let mut flags = 0u8;

        for bit in 0..8 {
            if i >= src.len() {
                break;
            }
            let max_len = (src.len() - i).min(16);
            let mut best_len = 0usize;
            let mut best_idx = 0usize;

            if max_len >= 2 {
                for idx in 0..RING_SIZE {
                    let mut sim_ring = ring;
                    let mut sim_rpos = rpos;
                    let mut mlen = 0usize;
                    for k in 0..max_len {
                        let b = sim_ring[(idx + k) & RING_MASK];
                        if b != src[i + k] {
                            break;
                        }
                        sim_ring[sim_rpos] = b;
                        sim_rpos = (sim_rpos + 1) & RING_MASK;
                        mlen += 1;
                    }
                    if mlen > best_len {
                        best_len = mlen;
                        best_idx = idx;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
            }

            if best_len >= 2 {
                let tok = ((best_idx as u8) << 4) | ((best_len - 1) as u8);
                out.push(tok);
                for k in 0..best_len {
                    let b = ring[(best_idx + k) & RING_MASK];
                    ring[rpos] = b;
                    rpos = (rpos + 1) & RING_MASK;
                }
                i += best_len;
            } else {
                flags |= 1 << bit;
                let b = src[i];
                out.push(b);
                ring[rpos] = b;
                rpos = (rpos + 1) & RING_MASK;
                i += 1;
            }
        }
        out[flag_pos] = flags;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_zeros_literals_and_overlapping_matches() {
        for sample in [
            b"".as_slice(),
            b"A",
            b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            b"AAAAAAAAAAAAAAAAAAAA",
            b"0123012301230123ABCDABCD",
            b"\x00\x01\x00\x01\x00\x01\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x00\x01",
        ] {
            let enc = encode(sample).unwrap();
            let dec = decode(&enc, Some(sample.len()), 1024).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());

            let dec_open = decode(&enc, None, 1024).unwrap();
            assert_eq!(dec_open.bytes, sample);
            assert_eq!(dec_open.consumed, enc.len());
        }
    }

    #[test]
    fn utilizes_zero_initialized_ring_at_start() {
        // 16 zero bytes at offset 0 should encode as 1 flag byte (0x00) + 1 token (idx=0, len=16 -> 0x0F).
        let zeros = [0u8; 16];
        let enc = encode(&zeros).unwrap();
        assert_eq!(enc, vec![0x00, 0x0F]);
        let dec = decode(&enc, Some(16), 64).unwrap();
        assert_eq!(dec.bytes, zeros);
        assert_eq!(dec.consumed, 2);
    }

    #[test]
    fn stops_at_declared_length_without_consuming_trailing_bytes() {
        let sample = b"ABCDABCDABCD";
        let mut enc = encode(sample).unwrap();
        let exact_len = enc.len();
        enc.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let dec = decode(&enc, Some(sample.len()), 1024).unwrap();
        assert_eq!(dec.bytes, sample);
        assert_eq!(dec.consumed, exact_len);
    }

    #[test]
    fn decode_with_history_prepopulates_ring() {
        // History "ABCD" occupies ring[0..4], rpos = 4.
        // Flag 0x00 -> ring match token 0x03 (idx=0, len=4) emits "ABCD".
        let dec = decode_with_history(&[0x00, 0x03], b"ABCD", Some(4), 64).unwrap();
        assert_eq!(dec.bytes, b"ABCD");
        assert_eq!(dec.consumed, 2);
    }

    #[test]
    fn rejects_truncation_overshoot_and_limits() {
        // Truncated flag / token
        assert!(matches!(
            decode(&[], Some(1), 64),
            Err(Error::Truncated { .. })
        ));
        assert!(matches!(
            decode(&[0x00], None, 64),
            Err(Error::Truncated { .. })
        ));
        assert!(matches!(
            decode(&[0x01], None, 64),
            Err(Error::Truncated { .. })
        ));

        // Overshoot declared length
        let enc = encode(&[0u8; 16]).unwrap(); // [0x00, 0x0F]
        assert!(matches!(
            decode(&enc, Some(8), 64),
            Err(Error::Malformed(_))
        ));

        // Exceeds max_output limit
        assert!(matches!(
            decode(&enc, Some(16), 8),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(matches!(
            decode(&enc, None, 8),
            Err(Error::ResourceLimit { .. })
        ));
    }
}
