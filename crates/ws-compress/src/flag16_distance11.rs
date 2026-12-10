//! Mode-prefixed LZ stream with 16-bit LSB-first flags and 11-bit distances.
//! Zero flag bits are literals; one bits carry a little-endian token whose low
//! eleven bits encode distance minus one and whose high five bits encode length
//! minus three. Matches copy forward, including overlap.
use crate::{copy_match, grow, DecodeOutcome, MAX_DECODED};
use formatkit_codec::sliding_window::HashMatcher;
use formatkit_core::{
    BitOrder, Error, InterleavedWordReader, InterleavedWordWidth, Reader, RefillPolicy, Result,
};

fn trunc(r: &InterleavedWordReader<'_>, needed: usize) -> Error {
    Error::Truncated {
        offset: r.position(),
        needed,
        available: r.remaining_bytes(),
    }
}

/// Read the 3-byte stream header (`mode`, `u16` little-endian output count)
/// and return the declared decoded size in bytes.
pub fn decoded_size(src: &[u8]) -> Result<usize> {
    let mut reader = Reader::new(src);
    let _mode = reader.u8()?;
    Ok(usize::from(reader.u16_le()?))
}

/// Decode a mode-prefixed stream within an explicit output budget.
///
/// The stream begins with a mode byte and a little-endian 16-bit output count.
/// Mode zero copies that many literal bytes. Any nonzero mode selects grouped
/// compressed commands. Compressed matches are emitted in full before the
/// 16-bit remaining count is checked again, matching the source control flow;
/// `max_output` bounds such output. A zero declared count consumes only the
/// three-byte header. Trailing bytes remain unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with explicitly supplied bytes immediately preceding the output.
/// No implicit fill or unknown prehistory is assumed. At most 2048 preceding
/// bytes are addressable by this grammar.
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut reader = Reader::new(src);
    let mode = reader.u8()?;
    let mut remaining = reader.u16_le()?;
    let declared = usize::from(remaining);
    grow(&[], declared, limit)?;
    let mut out = Vec::with_capacity(declared);

    if mode == 0 {
        let raw = reader.bytes(declared)?;
        out.extend_from_slice(raw);
        return Ok(DecodeOutcome {
            bytes: out,
            consumed: reader.pos(),
        });
    }

    let history = &history[history.len().saturating_sub(2048)..];
    let mut ir = InterleavedWordReader::at(
        src,
        reader.pos(),
        InterleavedWordWidth::U16Le,
        BitOrder::LsbFirst,
        RefillPolicy::Lazy,
    )
    .ok_or(Error::Truncated {
        offset: reader.pos(),
        needed: 1,
        available: 0,
    })?;
    while remaining != 0 {
        if !ir.read_bit().ok_or_else(|| trunc(&ir, 2))? {
            grow(&out, 1, limit)?;
            let b = ir.read_u8().ok_or_else(|| trunc(&ir, 1))?;
            out.push(b);
            remaining = remaining.wrapping_sub(1);
        } else {
            let token = usize::from(ir.read_u16_le().ok_or_else(|| trunc(&ir, 2))?);
            let distance = (token & 0x07ff) + 1;
            let length = (token >> 11) + 3;
            grow(&out, length, limit)?;
            copy_match(&mut out, history, distance, length, limit)?;
            remaining = remaining.wrapping_sub(length as u16);
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: ir.position(),
    })
}

/// Encode a payload as a mode-prefixed 16-bit LSB-flag, 11-bit distance LZ stream.
///
/// Selects compressed mode (`mode = 1`) when it shrinks the payload, and falls
/// back to raw literal mode (`mode = 0`) otherwise. Supports `0..=65535` bytes.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    let declared = u16::try_from(src.len()).map_err(|_| Error::ResourceLimit {
        resource: "decoded bytes",
        requested: src.len() as u64,
        limit: u64::from(u16::MAX),
    })?;
    if src.is_empty() {
        return Ok(vec![0, 0, 0]);
    }

    let mut compressed = Vec::with_capacity(3 + src.len());
    compressed.push(1);
    compressed.extend_from_slice(&declared.to_le_bytes());

    let mut matcher = HashMatcher::new(2048);
    let mut at = 0usize;
    let mut pending: Option<(usize, usize)> = None;
    while at < src.len() {
        let flag_at = compressed.len();
        compressed.extend_from_slice(&[0, 0]);
        let mut flags = 0u16;
        for bit in 0..16u32 {
            if at == src.len() {
                break;
            }
            let max_len = (src.len() - at).min(34);
            let current = pending.take().or_else(|| {
                if max_len >= 3 {
                    matcher.find_longest_match(src, at, 1, 3, max_len)
                } else {
                    None
                }
            });
            if let Some((distance, count)) = current {
                let count = count.min(max_len);
                if count < 34 && at + 1 < src.len() {
                    let next_max = (src.len() - (at + 1)).min(34);
                    if next_max >= 3 {
                        if let Some((next_dist, next_count)) =
                            matcher.find_longest_match(src, at + 1, 1, 3, next_max)
                        {
                            if next_count > count + 1 {
                                compressed.push(src[at]);
                                at += 1;
                                pending = Some((next_dist, next_count));
                                continue;
                            }
                        }
                    }
                }
                flags |= 1u16 << bit;
                let token = (((count - 3) << 11) | (distance - 1)) as u16;
                compressed.extend_from_slice(&token.to_le_bytes());
                at += count;
            } else {
                compressed.push(src[at]);
                at += 1;
            }
        }
        compressed[flag_at..flag_at + 2].copy_from_slice(&flags.to_le_bytes());
    }

    if compressed.len() <= 3 + src.len() {
        Ok(compressed)
    } else {
        let mut raw = Vec::with_capacity(3 + src.len());
        raw.push(0);
        raw.extend_from_slice(&declared.to_le_bytes());
        raw.extend_from_slice(src);
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use formatkit_core::Error;

    #[test]
    fn header_mode_literal_and_word_flag_order() {
        let raw = [0, 3, 0, b'A', b'B', b'C', 99];
        let decoded = decode(&raw, 3).unwrap();
        assert_eq!(decoded.bytes, b"ABC");
        assert_eq!(decoded.consumed, 6);

        let compressed = [1, 1, 0, 0, 0, b'Q'];
        let decoded = decode(&compressed, 1).unwrap();
        assert_eq!(decoded.bytes, b"Q");
        assert_eq!(decoded.consumed, compressed.len());
    }

    #[test]
    fn minimum_distance_overlap_and_token_field_split() {
        let stream = [1, 5, 0, 2, 0, b'A', 0, 8];
        let decoded = decode(&stream, 5).unwrap();
        assert_eq!(decoded.bytes, b"AAAAA");
        assert_eq!(decoded.consumed, stream.len());
    }

    #[test]
    fn full_word_flags_refill_lazily() {
        let mut stream = vec![1, 16, 0, 0, 0];
        stream.extend(0..16);
        stream.extend_from_slice(&[99, 100]);
        let decoded = decode(&stream, 16).unwrap();
        assert_eq!(decoded.bytes, (0..16).collect::<Vec<_>>());
        assert_eq!(decoded.consumed, 21);
    }

    #[test]
    fn explicit_history_and_unknown_history_refusal() {
        let stream = [1, 3, 0, 1, 0, 0, 0];
        assert!(decode(&stream, 3).is_err());
        assert_eq!(decode_with_history(&stream, b"Z", 3).unwrap().bytes, b"ZZZ");

        let mut history = vec![b'X'; 2048];
        history[0] = b'Y';
        let far = [1, 3, 0, 1, 0, 0xff, 0x07];
        assert_eq!(
            decode_with_history(&far, &history, 3).unwrap().bytes,
            b"YXX"
        );
    }

    #[test]
    fn source_does_not_clamp_a_final_match_to_the_declared_count() {
        // Declared count one, followed by a three-byte distance-one match.
        // The source decrements its 16-bit count for all three bytes, then
        // continues until zero; the bounded API must refuse the over-budget
        // continuation rather than return a silently clamped one-byte result.
        let mut stream = vec![1, 1, 0];
        for group_start in (0..1928).step_by(16) {
            let count = (1928 - group_start).min(16);
            let flags = if count == 16 {
                u16::MAX
            } else {
                (1u16 << count) - 1
            };
            stream.extend_from_slice(&flags.to_le_bytes());
            for token_index in group_start..group_start + count {
                let token = if token_index == 1926 {
                    0x8000u16
                } else {
                    0xf800u16
                };
                stream.extend_from_slice(&token.to_le_bytes());
            }
        }
        assert!(matches!(
            decode_with_history(&stream, b"Q", MAX_DECODED),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn zero_declared_size_truncation_and_resource_bounds() {
        assert_eq!(decode(&[1, 0, 0], 0).unwrap().consumed, 3);
        assert!(matches!(
            decode(&[1, 1, 0], 1),
            Err(Error::Truncated { .. })
        ));
        assert!(matches!(
            decode(&[1, 1, 0, 0, 0], 1),
            Err(Error::Truncated { offset: 5, .. })
        ));
        assert!(matches!(
            decode(&[1, 3, 0, 1, 0, 0], 3),
            Err(Error::Truncated { offset: 5, .. })
        ));
        assert!(matches!(
            decode(&[1, 2, 0], 1),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn encode_round_trips_compressed_and_raw_and_rejects_oversize() {
        for sample in [
            b"".as_slice(),
            b"A",
            b"ABABA",
            b"0123456789ABCDEF",
            &[0x5a; 4096],
        ] {
            let enc = encode(sample).unwrap();
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
        // Repeated data must actually compress (mode 1).
        let rep = vec![0x33u8; 1024];
        let enc_rep = encode(&rep).unwrap();
        assert_eq!(enc_rep[0], 1);
        assert!(enc_rep.len() < rep.len() / 4);
        // Oversized (> u16::MAX) is rejected.
        assert!(matches!(
            encode(&vec![0u8; usize::from(u16::MAX) + 1]),
            Err(Error::ResourceLimit { .. })
        ));
    }
}
