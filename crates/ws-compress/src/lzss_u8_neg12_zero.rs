//! LSB-first 8-bit flag LZSS with negated 12-bit distance and `0x0000` EOF token.
//!
//! Stream layout (no external length header):
//! - Read 1 flag byte `flags` and iterate bits `0..8` (LSB-first):
//!   - Bit `1`: read 1 literal byte and emit it.
//!   - Bit `0`: read 16-bit little-endian `token`:
//!     - `token == 0x0000`: end of stream (stop immediately).
//!     - `distance = 4096 - (token & 0x0FFF)` (`1..=4096`).
//!     - `length = (token >> 12) + 3` (`3..=18`).
//!     - Copy `length` bytes byte-by-byte from `out.len() - distance` (overlap allowed).
use crate::match_finder::HashChain;
use crate::{input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::flag_lzss::{
    decode_flag_lzss_actions, FlagAction, FlagBitOrder, FlagLzssConfig, FlagPolarity, FlagWidth,
    OvershootPolicy,
};
use formatkit_core::{u16_at, Error, Result, Writer};

/// Decode through the `0x0000` match token, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known bytes immediately before the destination (last 4096 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(4096)..];
    let limit = max_output.min(MAX_DECODED);
    let config = FlagLzssConfig {
        flag_width: FlagWidth::U8,
        bit_order: FlagBitOrder::LsbFirst,
        polarity: FlagPolarity::LiteralIsOne,
        overshoot: OvershootPolicy::Reject,
    };
    let mut saw_eof = false;
    let outcome = decode_flag_lzss_actions(src, history, None, limit, config, |buf, pos| {
        let token = u16_at(buf, pos)?;
        if token == 0 {
            saw_eof = true;
            return Ok((FlagAction::EndOfStream, 2));
        }
        let distance = 4096usize - usize::from(token & 0x0fff);
        let length = usize::from(token >> 12) + 3;
        Ok((FlagAction::LinearMatch { distance, length }, 2))
    })?;
    if !saw_eof {
        return Err(Error::Truncated {
            offset: src.len(),
            needed: 1,
            available: 0,
        });
    }
    Ok(DecodeOutcome {
        bytes: outcome.output,
        consumed: outcome.bytes_consumed,
    })
}

/// Deterministic greedy encoder emitting 8-bit LSB-first flag groups and a `0x0000` EOF token.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut w = Writer::new();
    let mut chain = HashChain::new(4096);
    let mut flags: u8 = 0;
    let mut bit: u8 = 0;
    let mut group = Vec::with_capacity(16);

    let flush = |w: &mut Writer, flags: &mut u8, bit: &mut u8, group: &mut Vec<u8>| {
        if *bit > 0 {
            w.u8(*flags);
            w.bytes(group);
            *flags = 0;
            *bit = 0;
            group.clear();
        }
    };

    let mut i = 0usize;
    while i < src.len() {
        let max_dist = i.min(4096);
        let mut matched = chain.find_best(src, i, 3, 18, max_dist);
        // `len == 3 && dist == 4096` would encode as `0x0000` (the EOF terminator).
        if let Some((4096, 3)) = matched {
            matched = chain.find_best(src, i, 3, 18, i.min(4095));
        }

        if let Some((dist, len)) = matched {
            let token = (((len - 3) as u16) << 12) | ((4096 - dist) as u16);
            debug_assert_ne!(token, 0);
            group.extend_from_slice(&token.to_le_bytes());
            chain.insert_range3(src, i, len);
            i += len;
        } else {
            flags |= 1u8 << bit;
            group.push(src[i]);
            chain.insert3(src, i);
            i += 1;
        }

        bit += 1;
        if bit == 8 {
            flush(&mut w, &mut flags, &mut bit, &mut group);
        }
    }

    // Emit EOF marker (flag bit 0 + 0x0000 LE) and flush the final group.
    group.extend_from_slice(&0u16.to_le_bytes());
    bit += 1;
    flush(&mut w, &mut flags, &mut bit, &mut group);

    Ok(w.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_literals_matches_and_overlap() {
        for sample in [
            b"".as_slice(),
            b"A",
            b"ABCDEFGH",
            b"AAAAAAAAAAAAAAAAAAAAAAAA",
            b"ABABABABABABABABABABABAB",
            b"0123456789ABCDEF0123456789ABCDEF0123456789",
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn avoids_eof_token_at_distance_4096_length_3() {
        // Place "XYZ" at offset 0 and again at offset 4096 (distance = 4096, length = 3).
        let mut data = vec![0u8; 4099];
        for (idx, b) in data[..4096].iter_mut().enumerate() {
            *b = ((idx * 37 + 11) & 0xff) as u8;
        }
        data[0] = 0xfa;
        data[1] = 0xfb;
        data[2] = 0xfc;
        data[4096] = 0xfa;
        data[4097] = 0xfb;
        data[4098] = 0xfc;

        let enc = encode(&data).unwrap();
        let dec = decode(&enc, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, data);
        assert_eq!(dec.consumed, enc.len());
    }

    #[test]
    fn distance_4096_length_4_and_max_length_18() {
        // Distance 4096 with length 4 encodes as token 0x1000 (non-zero, valid).
        let mut data = vec![0u8; 4100];
        for (idx, b) in data[..4096].iter_mut().enumerate() {
            *b = ((idx * 53 + 7) & 0xff) as u8;
        }
        data.copy_within(0..4, 4096);
        let enc = encode(&data).unwrap();
        let dec = decode(&enc, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, data);
        assert_eq!(dec.consumed, enc.len());

        // Hand-crafted stream: literal 'Z', match dist=1 len=18 (token = (15<<12) | 4095 = 0xFFFF), EOF.
        let raw = [0b0000_0001u8, b'Z', 0xff, 0xff, 0x00, 0x00, 0xaa];
        let dec = decode(&raw, 64).unwrap();
        assert_eq!(dec.bytes, vec![b'Z'; 19]);
        assert_eq!(dec.consumed, 6);
    }

    #[test]
    fn rejects_truncation_bad_distance_and_output_limit() {
        assert!(decode(&[], 64).is_err());
        // Missing EOF token
        assert!(decode(&[0xff, 1, 2, 3, 4, 5, 6, 7, 8], 64).is_err());
        // Truncated 16-bit match token
        assert!(decode(&[0x00, 0x00], 64).is_err());
        // Back-reference beyond history (dist=1 at empty output)
        assert!(decode(&[0x00, 0xff, 0x0f, 0x00, 0x00], 64).is_err());
        // Output limit exceeded
        let enc = encode(&[b'A'; 32]).unwrap();
        assert!(decode(&enc, 16).is_err());
        // History support
        let dec = decode_with_history(&[0x00, 0xfd, 0x0f, 0x00, 0x00], b"ABC", 16).unwrap();
        assert_eq!(dec.bytes, b"ABC");
    }
}
