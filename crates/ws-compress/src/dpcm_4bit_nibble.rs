//! 4-bit sign-magnitude nibble-delta DPCM audio stream with variable-length
//! hold RLE and 8-bit delta escape.
//!
//! Bytes are unpacked high nibble first (`(b >> 4) & 0x0f`, then `b & 0x0f`).
//! Deltas accumulate modulo 256 onto a 6-bit accumulator initialized to `0x20`
//! (or caller-supplied `init`), and each emitted unsigned 8-bit PCM sample is
//! `acc.wrapping_shl(2)` (mapping midpoint `0x20` to `0x80`):
//! - `0x0`: variable-length hold RLE repeating the current output sample:
//!   - `0, n1` (`n1 != 0`): repeat `n1` times (`1..=15` samples).
//!   - `0, 0, n2, n3` (`n2 != 0`): repeat `(n2 << 4) | n3` times (`16..=255`).
//!   - `0, 0, 0, n3, n4, n5, n6`: repeat
//!     `(((n3 << 12) | (n4 << 8) | (n5 << 4) | n6) & 0x7fff)` times (`1..=32767`).
//!
//!   Stops cleanly if the stream ends before the run count is complete or if a
//!   15-bit run count is zero.
//! - `0x8`: 8-bit delta escape — read next two nibbles `(hi, lo)`, add
//!   `(hi << 4) | lo` modulo 256 to `acc`, and emit `acc.wrapping_shl(2)`.
//!   Stops cleanly if fewer than 2 nibbles remain.
//! - `1..=7`: add `+1..=+7` modulo 256 to `acc` and emit `acc.wrapping_shl(2)`.
//! - `9..=15`: subtract `1..=7` (`nib & 0x07`, sign-magnitude) modulo 256 from
//!   `acc` and emit `acc.wrapping_shl(2)`.
//!
//! Stream extent is supplied by the enclosing carrier.
use crate::{grow, DecodeOutcome, MAX_STREAM_DECODED};
use formatkit_core::Result;

/// Default initial 6-bit PCM accumulator (`0x20 << 2 == 0x80` midpoint).
pub const DEFAULT_INIT: u8 = 0x20;

/// Default playback sample rate in Hz (12 kHz HBlank rate).
pub const DEFAULT_SAMPLE_RATE: u32 = 12_000;

#[inline]
fn nibble_at(src: &[u8], idx: usize) -> u8 {
    let b = src[idx >> 1];
    if idx & 1 == 0 {
        (b >> 4) & 0x0f
    } else {
        b & 0x0f
    }
}

/// Decode a carrier-bounded 4-bit nibble-delta DPCM stream starting from `0x20`.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_init(src, DEFAULT_INIT, max_output)
}

/// Decode a carrier-bounded 4-bit nibble-delta DPCM stream with explicit initial accumulator.
pub fn decode_with_init(src: &[u8], init: u8, max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_STREAM_DECODED);
    let total_nibbles = src.len().saturating_mul(2);
    let mut out = Vec::with_capacity(src.len().min(limit));
    let mut acc = init;
    let mut pos = 0usize;

    while pos < total_nibbles {
        let nib = nibble_at(src, pos);
        pos += 1;
        match nib {
            0x0 => {
                if pos >= total_nibbles {
                    break;
                }
                let n1 = nibble_at(src, pos);
                pos += 1;
                let rep = if n1 != 0 {
                    usize::from(n1)
                } else {
                    if pos >= total_nibbles {
                        break;
                    }
                    let n2 = nibble_at(src, pos);
                    pos += 1;
                    if n2 != 0 {
                        if pos >= total_nibbles {
                            break;
                        }
                        let n3 = nibble_at(src, pos);
                        pos += 1;
                        usize::from((n2 << 4) | n3)
                    } else {
                        if pos + 4 > total_nibbles {
                            break;
                        }
                        let hi = (nibble_at(src, pos) << 4) | nibble_at(src, pos + 1);
                        let lo = (nibble_at(src, pos + 2) << 4) | nibble_at(src, pos + 3);
                        pos += 4;
                        usize::from(u16::from_be_bytes([hi, lo]) & 0x7fff)
                    }
                };
                if rep == 0 {
                    break;
                }
                grow(&out, rep, limit)?;
                out.resize(out.len() + rep, acc.wrapping_shl(2));
            }
            0x8 => {
                if pos + 2 > total_nibbles {
                    break;
                }
                let hi = nibble_at(src, pos);
                let lo = nibble_at(src, pos + 1);
                pos += 2;
                let delta = (hi << 4) | lo;
                acc = acc.wrapping_add(delta);
                grow(&out, 1, limit)?;
                out.push(acc.wrapping_shl(2));
            }
            1..=7 => {
                acc = acc.wrapping_add(nib);
                grow(&out, 1, limit)?;
                out.push(acc.wrapping_shl(2));
            }
            _ => {
                // 9..=15 => sign-magnitude -1..=-7
                acc = acc.wrapping_sub(nib & 0x07);
                grow(&out, 1, limit)?;
                out.push(acc.wrapping_shl(2));
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: src.len(),
    })
}

/// Deterministic encoder for unsigned 8-bit PCM (initial 6-bit accumulator `0x20`).
///
/// Samples are quantized to 6-bit (`s >> 2`) so any stream of 6-bit-aligned
/// samples (`s & 0x03 == 0`) round-trips bit-for-bit.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    encode_with_init(src, DEFAULT_INIT)
}

/// Deterministic encoder with explicit initial 6-bit accumulator.
pub fn encode_with_init(src: &[u8], init: u8) -> Result<Vec<u8>> {
    grow(&[], src.len(), MAX_STREAM_DECODED)?;
    let mut nibbles = Vec::with_capacity(src.len());
    let mut acc = init & 0x3f;
    let mut i = 0usize;

    while i < src.len() {
        let target = src[i] >> 2;
        if target == acc {
            let mut run = 1usize;
            while i + run < src.len() && run < 0x7fff && (src[i + run] >> 2) == acc {
                run += 1;
            }
            if run <= 0x0f {
                nibbles.push(0x0);
                nibbles.push(run as u8);
            } else if run <= 0xff {
                nibbles.push(0x0);
                nibbles.push(0x0);
                nibbles.push(((run >> 4) & 0x0f) as u8);
                nibbles.push((run & 0x0f) as u8);
            } else {
                nibbles.push(0x0);
                nibbles.push(0x0);
                nibbles.push(0x0);
                nibbles.push(((run >> 12) & 0x0f) as u8);
                nibbles.push(((run >> 8) & 0x0f) as u8);
                nibbles.push(((run >> 4) & 0x0f) as u8);
                nibbles.push((run & 0x0f) as u8);
            }
            i += run;
            continue;
        }
        let sdiff = i16::from(target) - i16::from(acc);
        if (1..=7).contains(&sdiff) {
            nibbles.push(sdiff as u8);
        } else if (-7..=-1).contains(&sdiff) {
            nibbles.push(0x8 | ((-sdiff) as u8));
        } else {
            let diff = target.wrapping_sub(acc);
            nibbles.push(0x8);
            nibbles.push((diff >> 4) & 0x0f);
            nibbles.push(diff & 0x0f);
        }
        acc = target;
        i += 1;
    }

    // Pad odd nibble count with trailing 0x0 (incomplete hold RLE stops cleanly at EOF).
    if nibbles.len() & 1 != 0 {
        nibbles.push(0x0);
    }

    let mut out = Vec::with_capacity(nibbles.len() / 2);
    for pair in nibbles.chunks_exact(2) {
        out.push((pair[0] << 4) | (pair[1] & 0x0f));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use formatkit_core::Error;

    #[test]
    fn decodes_sign_magnitude_deltas_variable_rle_and_escape() {
        // init = 0x20 (output 0x80)
        // nibs:
        //   1       (+1 => acc=0x21, out=0x84)
        //   9       (-1 => acc=0x20, out=0x80)
        //   f       (-7 => acc=0x19, out=0x64)
        //   0 3     (short hold x3 => 0x64, 0x64, 0x64)
        //   0 0 1 0 (medium hold x16 => 16 x 0x64)
        //   8 1 0   (+0x10 => acc=0x29, out=0xa4)
        //   0       (trailing EOF pad)
        let stream = [0x19, 0xf0, 0x30, 0x01, 0x08, 0x10, 0x00];
        let got = decode(&stream, 64).unwrap();
        let mut expected = vec![0x84, 0x80, 0x64];
        expected.extend_from_slice(&[0x64; 19]);
        expected.push(0xa4);
        assert_eq!(got.bytes, expected);
        assert_eq!(got.consumed, stream.len());

        // Long 15-bit hold RLE: 0, 0, 0, 0, 1, 0, 4 => hold 0x0104 (260) samples of 0x80
        let long_hold = [0x00, 0x00, 0x10, 0x40];
        let got_long = decode(&long_hold, 512).unwrap();
        assert_eq!(got_long.bytes, vec![0x80; 260]);

        assert!(decode(&[], 0).unwrap().bytes.is_empty());
        // Truncated escape (0x8 followed by only 1 nibble before EOF) stops cleanly at EOF without panicking
        let trunc_escape = decode(&[0x8f], 16).unwrap();
        assert!(trunc_escape.bytes.is_empty());
        assert_eq!(trunc_escape.consumed, 1);
    }

    #[test]
    fn round_trips_6bit_pcm_all_rle_tiers_and_large_streams() {
        let mut samples = Vec::new();
        // Short hold (3), medium hold (20), long hold (300)
        samples.extend_from_slice(&[0x80; 3]);
        samples.extend_from_slice(&[0x84, 0x9c, 0x80, 0x64, 0x64]);
        samples.extend_from_slice(&[0x64; 20]);
        samples.extend_from_slice(&[0xfc, 0x00, 0x80]);
        samples.extend_from_slice(&[0x80; 300]);
        for i in 0..64u8 {
            samples.push(i << 2);
        }
        let encoded = encode(&samples).unwrap();
        let decoded = decode(&encoded, samples.len()).unwrap();
        assert_eq!(decoded.bytes, samples);
        assert_eq!(decoded.consumed, encoded.len());

        // > 64 KiB stream
        let n = 80 * 1024;
        let large: Vec<u8> = (0..n).map(|i| (((i / 3) & 0x3f) << 2) as u8).collect();
        let enc_large = encode(&large).unwrap();
        let dec_large = decode(&enc_large, n).unwrap();
        assert_eq!(dec_large.bytes, large);
        assert!(matches!(
            decode(&enc_large, n - 1),
            Err(Error::ResourceLimit { .. })
        ));
    }
}
