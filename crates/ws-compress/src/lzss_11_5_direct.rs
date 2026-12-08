//! Direct-distance 11/5 LZSS stream with a 4-byte header.
//!
//! Layout:
//! - `u16_le uncompressed_size`
//! - `u16_le tag` (2-byte stream tag word)
//! - 8-bit LSB-first flag byte:
//!   - `1`: 1 literal byte
//!   - `0`: `u16_le` back-reference word `w` with
//!     `length = ((w >> 8) & 0x1f) + 3` (`3..=34`) and
//!     direct negative distance `dist = ((w >> 13) << 8) | (w & 0xff)` (`1..=2047`).
use crate::{input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::flag_lzss::{
    decode_flag_lzss, encode_flag_lzss, BitOrder, FlagLzssConfig, FlagLzssEncodeConfig,
    FlagLzssMatch, FlagPolarity, FlagWidth,
};
use formatkit_core::{u16_at, Error, Reader, Result, Writer};

const MAX_DIST: usize = 2047;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 34;

/// Decode a direct-distance 11/5 LZSS stream.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let declared = usize::from(r.u16_le()?);
    let _tag = r.u16_le()?;
    let header_len = r.pos();
    let config = FlagLzssConfig::new(
        FlagWidth::U8,
        BitOrder::LsbFirst,
        FlagPolarity::LiteralIsOne,
    );
    let outcome = decode_flag_lzss(
        &src[header_len..],
        &[],
        declared,
        limit,
        config,
        |buf, pos| {
            let w = u16_at(buf, pos)?;
            let length = usize::from((w >> 8) & 0x1f) + MIN_MATCH;
            let distance = (usize::from(w >> 13) << 8) | usize::from(w & 0xff);
            if distance == 0 {
                return Err(Error::InvalidField {
                    what: "back-reference distance beyond available history",
                    value: 0,
                });
            }
            Ok((FlagLzssMatch { distance, length }, 2))
        },
    )?;
    Ok(DecodeOutcome {
        bytes: outcome.output,
        consumed: header_len + outcome.bytes_consumed,
    })
}

/// Deterministic encoder for direct-distance 11/5 LZSS streams with an explicit 16-bit header tag.
pub fn encode_with_tag(src: &[u8], tag: u16) -> Result<Vec<u8>> {
    input_size(src)?;
    let declared = u16::try_from(src.len()).map_err(|_| Error::ResourceLimit {
        resource: "decoded bytes",
        requested: src.len() as u64,
        limit: u64::from(u16::MAX),
    })?;
    let mut w = Writer::new();
    w.u16_le(declared);
    w.u16_le(tag);
    if src.is_empty() {
        return Ok(w.into_vec());
    }

    let config = FlagLzssConfig::new(
        FlagWidth::U8,
        BitOrder::LsbFirst,
        FlagPolarity::LiteralIsOne,
    );
    let enc_cfg = FlagLzssEncodeConfig::new(config, MAX_DIST, MIN_MATCH, MAX_MATCH);
    let body = encode_flag_lzss(src, enc_cfg, |best_dist, best_len, group| {
        let word = (((best_dist >> 8) as u16) << 13)
            | ((((best_len - MIN_MATCH) & 0x1f) as u16) << 8)
            | ((best_dist & 0xff) as u16);
        group.extend_from_slice(&word.to_le_bytes());
        Ok(())
    })?;
    w.bytes(&body);

    Ok(w.into_vec())
}

/// Deterministic encoder for direct-distance 11/5 LZSS streams using a zero header tag.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    encode_with_tag(src, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_literals_and_overlapping_matches() {
        let mut payload = b"ABCDABCDABCDABCD".to_vec();
        payload.extend_from_slice(&[0x5a; 48]);
        payload.extend_from_slice(b"tail-bytes-0123456789");

        for tag in [0x0000u16, 0x7361u16] {
            let enc = encode_with_tag(&payload, tag).unwrap();
            assert!(enc.len() < payload.len());
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn empty_stream_and_error_checks() {
        let enc = encode(&[]).unwrap();
        assert_eq!(enc, vec![0, 0, 0, 0]);
        let dec = decode(&enc, 64).unwrap();
        assert!(dec.bytes.is_empty());
        assert_eq!(dec.consumed, 4);

        // Zero distance rejected
        let bad_dist = [0x04, 0x00, 0x00, 0x00, 0x01, 0xaa, 0x00, 0x00];
        assert!(matches!(
            decode(&bad_dist, 64),
            Err(Error::InvalidField { .. })
        ));

        // Match overshoot rejected
        let overshoot = [0x03, 0x00, 0x00, 0x00, 0x01, 0xaa, 0x01, 0x00];
        assert!(matches!(decode(&overshoot, 64), Err(Error::Malformed(_))));

        // Truncated header rejected
        assert!(matches!(
            decode(&[0x04, 0x00], 64),
            Err(Error::Truncated { .. })
        ));

        // max_output cap rejected
        let enc = encode(b"0123456789ABCDEF").unwrap();
        assert!(matches!(decode(&enc, 8), Err(Error::ResourceLimit { .. })));
    }
}
