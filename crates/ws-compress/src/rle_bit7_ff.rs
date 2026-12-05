//! Headerless bit-7 PackBits-style byte RLE terminated by `0xFF`.
//!
//! Token grammar (loop until `0xFF` terminator):
//! - `0x00..=0x7F`: copy `c + 1` (`1..=128`) literal bytes verbatim.
//! - `0x80..=0xFE`: repeat the single next byte `(c & 0x7F) + 2` (`2..=128`) times.
//! - `0xFF`: end of stream (consumed).
use crate::{grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Reader, Result, Writer};

/// Decode a bit-7 RLE stream terminated by `0xFF`.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let mut out = Vec::new();

    loop {
        let ctrl = r.u8()?;
        if ctrl == 0xff {
            break;
        }
        if (ctrl & 0x80) == 0 {
            let count = usize::from(ctrl) + 1;
            grow(&out, count, limit)?;
            out.extend_from_slice(r.bytes(count)?);
        } else {
            let count = usize::from(ctrl & 0x7f) + 2;
            let value = r.u8()?;
            grow(&out, count, limit)?;
            out.resize(out.len() + count, value);
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Decode with an explicit history prefix (unused by this RLE grammar).
pub fn decode_with_history(
    src: &[u8],
    _history: &[u8],
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode(src, max_output)
}

/// Deterministic encoder for bit-7 `0xFF`-terminated byte RLE.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut w = Writer::new();
    let n = src.len();
    let mut i = 0usize;

    while i < n {
        let b = src[i];
        let mut run = 1usize;
        while i + run < n && run < 128 && src[i + run] == b {
            run += 1;
        }
        if run >= 3 {
            w.u8(0x80 | ((run - 2) as u8));
            w.u8(b);
            i += run;
        } else {
            let lit_start = i;
            let mut lit_len = 0usize;
            while i < n && lit_len < 128 {
                let cur = src[i];
                let mut look = 1usize;
                while i + look < n && look < 3 && src[i + look] == cur {
                    look += 1;
                }
                if look >= 3 {
                    break;
                }
                i += 1;
                lit_len += 1;
            }
            w.u8((lit_len - 1) as u8);
            w.bytes(&src[lit_start..lit_start + lit_len]);
        }
    }

    w.u8(0xff);
    Ok(w.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use formatkit_core::Error;

    #[test]
    fn round_trips_empty_literals_repeats_and_max_runs() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x42],
            vec![0xaa, 0xaa],
            vec![0xaa; 3],
            vec![0x55; 128],
            vec![0x55; 260],
            (0..200u8).collect(),
            {
                let mut v = Vec::new();
                v.extend_from_slice(&[0x00; 130]);
                v.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7]);
                v.extend_from_slice(&[0xff; 64]);
                v.extend_from_slice(&[0xfe, 0x80, 0x7f, 0x00]);
                v
            },
        ];

        for raw in cases {
            let enc = encode(&raw).unwrap();
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, raw);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&enc, &[0x11, 0x22], MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }
    }

    #[test]
    fn decodes_explicit_repeat_of_two() {
        // 0x80 -> repeat next byte (0 + 2) = 2 times, then 0xFF terminator.
        let stream = [0x80, 0xab, 0x00, 0xcd, 0xfe, 0xef, 0xff, 0x99];
        let dec = decode(&stream, MAX_DECODED).unwrap();
        let mut expected = vec![0xab, 0xab, 0xcd];
        expected.resize(expected.len() + 128, 0xef);
        assert_eq!(dec.bytes, expected);
        assert_eq!(dec.consumed, 7);
    }

    #[test]
    fn rejects_truncated_and_overflow_streams() {
        assert!(matches!(decode(&[], 64), Err(Error::Truncated { .. })));
        // Literal count 3 (ctrl=2) with only 2 bytes following
        assert!(matches!(
            decode(&[0x02, 0x11, 0x22], 64),
            Err(Error::Truncated { .. })
        ));
        // Repeat control without value byte
        assert!(matches!(decode(&[0x85], 64), Err(Error::Truncated { .. })));
        // Missing 0xFF terminator
        assert!(matches!(
            decode(&[0x00, 0x42], 64),
            Err(Error::Truncated { .. })
        ));
        // Exceeds max_output
        assert!(matches!(
            decode(&[0x8a, 0x00, 0xff], 8),
            Err(Error::ResourceLimit { .. })
        ));
    }
}
