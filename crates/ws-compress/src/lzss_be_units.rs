//! Explicit BE unit-count carrier and LSB literal flags with direct BE distance.
//! Conversion is bounded and feeds the existing externally sized decoder.
use crate::{copy_match, grow, input_size, lzss_12, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::HashMatcher;
use formatkit_core::{Error, Reader, Result};

pub struct Normalized {
    pub bytes: Vec<u8>,
    pub stored_consumed: usize,
    pub decoded_size: usize,
    pub header_count: u16,
}
fn invalid(code: &str) -> Error {
    Error::Malformed(format!("token.{code}"))
}
pub fn normalize(
    src: &[u8],
    unit_size: u8,
    source_width: u8,
    max_output: usize,
) -> Result<Normalized> {
    if !matches!(unit_size, 16 | 32) {
        return Err(invalid("invalid-unit"));
    }
    if !matches!(source_width, 16 | 32) {
        return Err(invalid("invalid-width"));
    }
    let mut r = Reader::new(src);
    let header_count = r.u16_be()?;
    if header_count == 0 {
        return Err(invalid("zero-header"));
    }
    let size = usize::from(header_count) * usize::from(unit_size);
    if source_width == 16 && size > 65535 {
        return Err(invalid("source-width-overflow"));
    }
    grow(&[], size, max_output.min(MAX_DECODED))?;
    let mut bytes = Vec::new();
    let mut produced = 0;
    while produced < size {
        let flags = r.u8()?;
        bytes.push(flags);
        for bit in 0..8 {
            if produced == size {
                break;
            }
            if flags & (1 << bit) != 0 {
                bytes.push(r.u8()?);
                produced += 1;
            } else {
                let first = usize::from(r.u8()?);
                let second = usize::from(r.u8()?);
                let distance = (first << 4) | (second >> 4);
                let count = (second & 15) + 3;
                if distance == 0 {
                    return Err(invalid("zero-distance"));
                }
                if distance > produced {
                    return Err(invalid("unknown-history"));
                }
                if count > size - produced {
                    return Err(invalid("token-overshoot"));
                }
                let token = (((count - 3) << 12) | (distance - 1)) as u16;
                bytes.extend_from_slice(&token.to_le_bytes());
                produced += count;
            }
        }
    }
    Ok(Normalized {
        bytes,
        stored_consumed: r.pos(),
        decoded_size: size,
        header_count,
    })
}
pub fn decode(
    src: &[u8],
    unit_size: u8,
    source_width: u8,
    max_output: usize,
) -> Result<DecodeOutcome> {
    decode_with_clamp(src, unit_size, source_width, false, max_output)
}

/// Decode a BE unit-count LZSS stream, optionally clamping the final match
/// length to the remaining output bytes instead of rejecting overshoot.
pub fn decode_with_clamp(
    src: &[u8],
    unit_size: u8,
    source_width: u8,
    clamp_output: bool,
    max_output: usize,
) -> Result<DecodeOutcome> {
    if !clamp_output {
        let n = normalize(src, unit_size, source_width, max_output)?;
        let mut decoded = lzss_12::decode(&n.bytes, n.decoded_size, max_output)?;
        if decoded.consumed != n.bytes.len() {
            return Err(invalid("normalized-extent"));
        }
        decoded.consumed = n.stored_consumed;
        return Ok(decoded);
    }

    if !matches!(unit_size, 16 | 32) {
        return Err(invalid("invalid-unit"));
    }
    if !matches!(source_width, 16 | 32) {
        return Err(invalid("invalid-width"));
    }
    let mut r = Reader::new(src);
    let header_count = r.u16_be()?;
    if header_count == 0 {
        return Err(invalid("zero-header"));
    }
    let size = usize::from(header_count) * usize::from(unit_size);
    if source_width == 16 && size > 65535 {
        return Err(invalid("source-width-overflow"));
    }
    let limit = max_output.min(MAX_DECODED);
    grow(&[], size, limit)?;

    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        let flags = r.u8()?;
        for bit in 0..8 {
            if out.len() >= size {
                break;
            }
            if flags & (1 << bit) != 0 {
                out.push(r.u8()?);
            } else {
                let first = usize::from(r.u8()?);
                let second = usize::from(r.u8()?);
                let distance = (first << 4) | (second >> 4);
                let mut count = (second & 15) + 3;
                if distance == 0 {
                    return Err(invalid("zero-distance"));
                }
                if distance > out.len() {
                    return Err(invalid("unknown-history"));
                }
                let remaining = size - out.len();
                let clamped = count > remaining;
                if clamped {
                    count = remaining;
                }
                copy_match(&mut out, &[], distance, count, limit)?;
                if clamped {
                    break;
                }
            }
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: r.pos(),
    })
}

/// Encode a payload into a big-endian unit-count LZSS stream.
///
/// `unit_size` must be `16` or `32`, `source_width` must be `16` or `32`, and
/// `src.len()` must be a positive multiple of `unit_size` fitting within
/// `MAX_DECODED` (and `65535` when `source_width == 16`).
pub fn encode(src: &[u8], unit_size: u8, source_width: u8) -> Result<Vec<u8>> {
    if !matches!(unit_size, 16 | 32) {
        return Err(invalid("invalid-unit"));
    }
    if !matches!(source_width, 16 | 32) {
        return Err(invalid("invalid-width"));
    }
    input_size(src)?;
    let unit = usize::from(unit_size);
    if src.is_empty() || !src.len().is_multiple_of(unit) {
        return Err(Error::InvalidField {
            what: "lzss-be-units input length must be a positive multiple of unit_size",
            value: src.len() as u64,
        });
    }
    if source_width == 16 && src.len() > 65535 {
        return Err(invalid("source-width-overflow"));
    }
    let header_count = u16::try_from(src.len() / unit).map_err(|_| Error::ResourceLimit {
        resource: "unit count",
        requested: (src.len() / unit) as u64,
        limit: u64::from(u16::MAX),
    })?;

    let mut out = Vec::with_capacity(2 + src.len());
    out.extend_from_slice(&header_count.to_be_bytes());

    let mut matcher = HashMatcher::new(4095);
    let mut at = 0usize;
    let mut pending: Option<(usize, usize)> = None;
    while at < src.len() {
        let flag_at = out.len();
        out.push(0);
        let mut flags = 0u8;
        for bit in 0..8u32 {
            if at == src.len() {
                break;
            }
            let max_len = (src.len() - at).min(18);
            let current = pending.take().or_else(|| {
                if max_len >= 3 {
                    matcher.find_longest_match(src, at, 1, 3, max_len)
                } else {
                    None
                }
            });
            if let Some((distance, count)) = current {
                let count = count.min(max_len);
                if count < 18 && at + 1 < src.len() {
                    let next_max = (src.len() - (at + 1)).min(18);
                    if next_max >= 3 {
                        if let Some((next_dist, next_count)) =
                            matcher.find_longest_match(src, at + 1, 1, 3, next_max)
                        {
                            if next_count > count + 1 {
                                flags |= 1u8 << bit;
                                out.push(src[at]);
                                at += 1;
                                pending = Some((next_dist, next_count));
                                continue;
                            }
                        }
                    }
                }
                let first = (distance >> 4) as u8;
                let second = (((distance & 0x0f) << 4) | (count - 3)) as u8;
                out.push(first);
                out.push(second);
                at += count;
            } else {
                flags |= 1u8 << bit;
                out.push(src[at]);
                at += 1;
            }
        }
        out[flag_at] = flags;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn literals(size: usize, unit: u8) -> Vec<u8> {
        let mut b = ((size / usize::from(unit)) as u16).to_be_bytes().to_vec();
        for _ in 0..size / 8 {
            b.push(255);
            b.extend_from_slice(b"abcdefgh");
        }
        b
    }
    #[test]
    fn flags_overlap_suffix_and_partial_flag() {
        let mut b = vec![0, 1, 1, b'A', 0, 29]; // literal then distance1/count16 -> overshoot
        assert!(decode(&b, 16, 16, 16).is_err());
        b[5] = 28; // count15, exactly 16 output; six unused flag bits
        b.extend_from_slice(&[0xde, 0xad]);
        let n = normalize(&b, 16, 16, 16).unwrap();
        let got = decode(&b, 16, 16, 16).unwrap();
        assert_eq!(got.bytes, vec![b'A'; 16]);
        assert_eq!(got.consumed, 6);
        assert_eq!(n.bytes, vec![1, b'A', 0, 192]);
        assert_eq!(n.stored_consumed, 6);
        for cut in 0..6 {
            assert!(decode(&b[..cut], 16, 16, 16).is_err());
        }
    }
    #[test]
    fn limits_and_refusals() {
        for (src, u, w, cap) in [
            (&[0, 0][..], 16, 16, 16),
            (&[0, 1, 0, 0, 0], 16, 16, 16),
            (&[0, 1, 0, 0, 16], 16, 16, 16),
            (&[0, 1], 8, 16, 16),
            (&[0, 1], 16, 8, 16),
            (&[0, 1], 16, 16, 15),
        ] {
            assert!(decode(src, u, w, cap).is_err());
        }
        let max = literals(65536, 16);
        assert!(decode(&max, 16, 16, 65536).is_err());
        assert_eq!(decode(&max, 16, 32, 65536).unwrap().bytes.len(), 65536);
        assert!(decode(&max, 16, 32, 65535).is_err());
        assert_eq!(
            decode(&literals(65520, 16), 16, 16, 65536)
                .unwrap()
                .bytes
                .len(),
            65520
        );
        assert!(decode(&[0x10, 1], 16, 32, usize::MAX).is_err());
    }

    #[test]
    fn clamp_output_allows_final_match_overshoot() {
        // 1 unit of 16 bytes: literal 'A', then distance=1, count=16 -> 17 > 16
        let b = vec![0, 1, 1, b'A', 0, 29];
        assert!(decode(&b, 16, 16, 16).is_err());
        let clamped = decode_with_clamp(&b, 16, 16, true, 16).unwrap();
        assert_eq!(clamped.bytes, vec![b'A'; 16]);
        assert_eq!(clamped.consumed, 6);

        // Clamping when only 1 byte remains (count 3 -> clamped to 1)
        let mut s = vec![0, 1, 0xff];
        s.extend_from_slice(&[b'X'; 8]);
        s.push(0x7f); // 7 literals + 1 backref
        s.extend_from_slice(&[b'Y'; 7]);
        s.extend_from_slice(&[0x00, 0x10]); // dist=1, count=3, remaining=1
        assert!(decode(&s, 16, 16, 16).is_err());
        let clamped1 = decode_with_clamp(&s, 16, 16, true, 16).unwrap();
        assert_eq!(clamped1.bytes.len(), 16);
        assert_eq!(clamped1.bytes[15], b'Y');
        assert_eq!(clamped1.consumed, s.len());
    }

    #[test]
    fn encode_round_trips_16_and_32_units_and_rejects_invalid() {
        for (unit, width, len) in [
            (16u8, 16u8, 16usize),
            (16, 16, 512),
            (32, 16, 320),
            (16, 32, 65536),
            (32, 32, 65536),
        ] {
            let payload: Vec<u8> = (0..len).map(|i| ((i / 5 + i % 13) & 0xff) as u8).collect();
            let enc = encode(&payload, unit, width).unwrap();
            let dec = decode(&enc, unit, width, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload);
            assert_eq!(dec.consumed, enc.len());
        }
        let rep = vec![0xAA; 1024];
        let enc_rep = encode(&rep, 16, 16).unwrap();
        assert!(enc_rep.len() < rep.len() / 3);
        assert!(encode(&[], 16, 16).is_err());
        assert!(encode(&[0u8; 15], 16, 16).is_err());
        assert!(encode(&[0u8; 16], 8, 16).is_err());
        assert!(encode(&[0u8; 16], 16, 8).is_err());
        assert!(encode(&vec![0u8; 65536], 16, 16).is_err());
    }
}
