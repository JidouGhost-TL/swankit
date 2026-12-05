//! 1-byte-token 4-bit distance / 4-bit length LSB-flag LZ77 stream.
//!
//! Stream consists of repeating 9-byte groups (final group may be truncated):
//! - Byte `0`: `flags: u8`, scanned LSB-first (`bit = 0..8`).
//! - For each bit `b` in `0..8`:
//!   - `(flags >> b) & 1 == 1`: read 1 literal byte `v` and emit `v`.
//!   - `(flags >> b) & 1 == 0`: read 1 token byte `tok`:
//!     - `dist   = (tok >> 4) + 1` (`1..=16` bytes back)
//!     - `length = (tok & 0x0F) + 1` (`1..=16` bytes copied sequentially, supporting RLE overlap).
//!
//! Stream extent is supplied by the enclosing carrier (and optionally validated
//! against an explicit `decoded_length`).
use crate::{grow, DecodeOutcome, MAX_DECODED};
use formatkit_codec::flag_lzss::{
    decode_flag_lzss_actions, FlagAction, FlagBitOrder, FlagLzssConfig, FlagPolarity, FlagWidth,
    OvershootPolicy,
};
use formatkit_codec::sliding_window::find_longest_match;
use formatkit_core::{u8_at, Error, Result};

/// Decode a carrier-bounded 4-bit/4-bit LSB-flag LZ77 stream.
pub fn decode(
    src: &[u8],
    decoded_length: Option<usize>,
    max_output: usize,
) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let config = FlagLzssConfig {
        flag_width: FlagWidth::U8,
        bit_order: FlagBitOrder::LsbFirst,
        polarity: FlagPolarity::LiteralIsOne,
        overshoot: OvershootPolicy::Reject,
    };
    let outcome = decode_flag_lzss_actions(src, &[], decoded_length, limit, config, |buf, pos| {
        let b = u8_at(buf, pos)?;
        let distance = usize::from(b >> 4) + 1;
        let length = usize::from(b & 0x0f) + 1;
        Ok((FlagAction::LinearMatch { distance, length }, 1))
    })
    .map_err(|err| match (decoded_length, err) {
        (Some(expected), Error::Truncated { .. }) => {
            Error::Malformed(format!("lz44 truncated before expected {expected} bytes"))
        }
        (_, other) => other,
    })?;

    Ok(DecodeOutcome {
        bytes: outcome.output,
        consumed: outcome.bytes_consumed,
    })
}

/// Deterministic greedy encoder for the 4-bit/4-bit LSB-flag LZ77 format.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    grow(&[], src.len(), MAX_DECODED)?;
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
            if let Some((best_dist, best_len)) = find_longest_match(src, i, 1, 16, 2, 16) {
                let tok = (((best_dist - 1) as u8) << 4) | ((best_len - 1) as u8);
                out.push(tok);
                i += best_len;
            } else {
                flags |= 1 << bit;
                out.push(src[i]);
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
    fn round_trips_literals_and_overlapping_matches() {
        for sample in [
            b"".as_slice(),
            b"A",
            b"AAAAAAAAAAAAAAAAAAAA",
            b"0123012301230123ABCDABCD",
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
    fn rejects_invalid_distance_and_length_mismatch() {
        // Backref at position 0 (no history)
        assert!(decode(&[0x00, 0x00], None, 64).is_err());
        let enc = encode(b"ABCDEFABCDEF").unwrap();
        assert!(decode(&enc, Some(8), 64).is_err());
        assert!(decode(&enc, Some(99), 64).is_err());
        assert!(matches!(
            decode(&enc, None, 11),
            Err(Error::ResourceLimit { .. })
        ));
        // Truncated input when decoded_length requires more bytes
        assert!(matches!(
            decode(&enc[..enc.len() - 1], Some(12), 64),
            Err(Error::Malformed(_))
        ));
    }
}
