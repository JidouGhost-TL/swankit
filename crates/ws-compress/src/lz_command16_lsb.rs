//! Counted commands with a lazy, interleaved least-significant-bit flag stream.
use crate::{input_size, DecodeOutcome, MAX_DECODED};
use formatkit_codec::counted_lsb;
use formatkit_codec::sliding_window::HashMatcher;
use formatkit_core::{Error, Reader, Result, WorkBudget, WorkLimits};

/// Decode with no bytes available before the output window.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with explicit bytes immediately before the output window.
/// Only the last 4096 bytes can be reached by this grammar.
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let mut reader = Reader::new(src);
    let command_count = reader.u16_be()?;
    let header_len = reader.pos();
    let limit = max_output.min(MAX_DECODED);
    let mut work = WorkBudget::new(WorkLimits::unlimited());
    let decoded = counted_lsb::decode_with_work(
        &src[header_len..],
        u32::from(command_count),
        history,
        limit,
        &mut work,
    )?;
    let (bytes, extent, _permit) = decoded.into_parts();
    Ok(DecodeOutcome {
        bytes,
        consumed: header_len + extent.consumed,
    })
}

/// Encode a payload as counted commands with a lazy, interleaved LSB-first flag stream.
///
/// Supports `0..=MAX_DECODED` bytes. Uses single-byte literals (`0`), literal
/// runs (`10`, `11..=266` bytes), and backreferences (`11`, distance `1..=4096`,
/// length `3..=273`).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut out = Vec::with_capacity(2 + src.len());
    out.extend_from_slice(&[0u8; 2]); // placeholder for big-endian command count
    if src.is_empty() {
        return Ok(out);
    }

    let mut flag_byte_pos = 0usize;
    let mut bits_used = 8u8;
    let mut commands = 0usize;

    let write_bit = |out: &mut Vec<u8>, flag_pos: &mut usize, used: &mut u8, bit: bool| {
        if *used == 8 {
            *flag_pos = out.len();
            out.push(0);
            *used = 0;
        }
        if bit {
            out[*flag_pos] |= 1u8 << *used;
        }
        *used += 1;
    };

    let flush_literals = |out: &mut Vec<u8>,
                          flag_pos: &mut usize,
                          used: &mut u8,
                          commands: &mut usize,
                          mut lit: &[u8]| {
        while lit.len() >= 11 {
            let chunk = lit.len().min(266);
            write_bit(out, flag_pos, used, true);
            write_bit(out, flag_pos, used, false);
            out.push((chunk - 11) as u8);
            out.extend_from_slice(&lit[..chunk]);
            *commands += 1;
            lit = &lit[chunk..];
        }
        for &b in lit {
            write_bit(out, flag_pos, used, false);
            out.push(b);
            *commands += 1;
        }
    };

    let mut matcher = HashMatcher::new(4096);
    let mut at = 0usize;
    let mut lit_start = 0usize;
    let mut pending: Option<(usize, usize)> = None;

    while at < src.len() {
        let max_len = (src.len() - at).min(273);
        let current = pending.take().or_else(|| {
            if max_len >= 3 {
                matcher.find_longest_match(src, at, 1, 3, max_len)
            } else {
                None
            }
        });
        if let Some((distance, count)) = current {
            let count = count.min(max_len);
            if count < 273 && at + 1 < src.len() {
                let next_max = (src.len() - (at + 1)).min(273);
                if next_max >= 3 {
                    if let Some((next_dist, next_count)) =
                        matcher.find_longest_match(src, at + 1, 1, 3, next_max)
                    {
                        if next_count > count + 1 {
                            at += 1;
                            pending = Some((next_dist, next_count));
                            continue;
                        }
                    }
                }
            }
            if at > lit_start {
                flush_literals(
                    &mut out,
                    &mut flag_byte_pos,
                    &mut bits_used,
                    &mut commands,
                    &src[lit_start..at],
                );
            }
            write_bit(&mut out, &mut flag_byte_pos, &mut bits_used, true);
            write_bit(&mut out, &mut flag_byte_pos, &mut bits_used, true);
            if count <= 17 {
                let token = (((count - 2) << 12) | (distance - 1)) as u16;
                out.extend_from_slice(&token.to_le_bytes());
            } else {
                let token = (distance - 1) as u16;
                out.extend_from_slice(&token.to_le_bytes());
                out.push((count - 18) as u8);
            }
            commands += 1;
            at += count;
            lit_start = at;
        } else {
            at += 1;
        }
    }
    if at > lit_start {
        flush_literals(
            &mut out,
            &mut flag_byte_pos,
            &mut bits_used,
            &mut commands,
            &src[lit_start..at],
        );
    }

    let count_u16 = u16::try_from(commands).map_err(|_| Error::ResourceLimit {
        resource: "command count",
        requested: commands as u64,
        limit: u64::from(u16::MAX),
    })?;
    out[0..2].copy_from_slice(&count_u16.to_be_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use formatkit_core::Error;

    #[test]
    fn catalog_selection_is_explicit_and_read_write() {
        let format = crate::catalog::FORMATS
            .iter()
            .find(|format| format.id == crate::catalog::LZ_COMMAND16_LSB_ID)
            .expect("command codec catalog entry");
        assert_eq!(format.decoder, Some("ws-lz-command16-lsb"));
        assert!(format.probes.is_empty());
        assert!(format.capabilities.decode);
        assert!(format.capabilities.write);

        let support = crate::catalog::EMBEDDED
            .iter()
            .find(|support| support.id == crate::catalog::LZ_COMMAND16_LSB_ID)
            .expect("explicit embedded support row");
        assert!(matches!(
            support.context,
            formatkit_catalog::catalog::ContextRequirement::ExplicitSelection
        ));
        assert!(support.detectable_carrier.is_none());
        assert_eq!(support.local_discriminator, "lz-command16-lsb");
    }

    #[test]
    fn zero_count_consumes_only_big_endian_count() {
        let decoded = decode(&[0, 0, 0xaa, 0xbb], 0).unwrap();
        assert!(decoded.bytes.is_empty());
        assert_eq!(decoded.consumed, 2);
    }

    #[test]
    fn flags_refill_after_eight_commands_and_tail_is_not_consumed() {
        let source = [
            0, 9, 0, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', 0, b'i', 0xee,
        ];
        let decoded = decode(&source, 9).unwrap();
        assert_eq!(decoded.bytes, b"abcdefghi");
        assert_eq!(decoded.consumed, 13);
    }

    #[test]
    fn independent_source_vectors_cover_lazy_selector_refill_and_overlap() {
        // The independently frozen source model's two-command witness:
        // flags 06, literal A, then LE16 token 1000 => A followed by AAA.
        let source = [0, 2, 0x06, b'A', 0x00, 0x10];
        let decoded = decode(&source, 4).unwrap();
        assert_eq!(decoded.bytes, b"AAAA");
        assert_eq!(decoded.consumed, 6);

        // Seven literals use bits 0..6. The second branch bit for command 8
        // is fetched from the next flag byte before reading its token.
        let source = [
            0, 8, 0x80, b'A', b'B', b'C', b'D', b'E', b'F', b'G', 0x01, 0x00, 0x10,
        ];
        let decoded = decode(&source, 10).unwrap();
        assert_eq!(decoded.bytes, b"ABCDEFGGGG");
        assert_eq!(decoded.consumed, 13);
    }

    #[test]
    fn run_selector_and_literal_bytes_are_interleaved() {
        // Command 1 is literal; command 2 is 10 + zero byte + eleven literals.
        let source = [
            0, 2, 0x02, b'A', 0, b'B', b'C', b'D', b'E', b'F', b'G', b'H', b'I', b'J', b'K', b'L',
            0xee,
        ];
        let decoded = decode(&source, 12).unwrap();
        assert_eq!(decoded.bytes, b"ABCDEFGHIJKL");
        assert_eq!(decoded.consumed, 16);
    }

    #[test]
    fn backreference_fields_and_forward_overlap() {
        // Literal X, then distance 1 / length 3 (token 0x1000).
        let source = [0, 2, 0x06, b'X', 0x00, 0x10, 0xee];
        let decoded = decode(&source, 4).unwrap();
        assert_eq!(decoded.bytes, b"XXXX");
        assert_eq!(decoded.consumed, 6);

        // Zero length nibble consumes one extra byte: 0 + 18, with distance 1.
        let extended = [0, 2, 0x06, b'Y', 0, 0, 0, 0xee];
        let decoded = decode(&extended, 19).unwrap();
        assert_eq!(decoded.bytes, [b'Y'; 19]);
        assert_eq!(decoded.consumed, 7);
    }

    #[test]
    fn maximum_match_extension_and_literal_run_lengths() {
        // Nonzero high nibble 15 means 17; zero nibble plus 255 means 273.
        let short_match = [0, 1, 0x03, 0, 0xf0];
        let decoded = decode_with_history(&short_match, b"Q", 17).unwrap();
        assert_eq!(decoded.bytes, [b'Q'; 17]);
        assert_eq!(decoded.consumed, 5);
        let long_match = [0, 1, 0x03, 0, 0, 255];
        let decoded = decode_with_history(&long_match, b"Q", 273).unwrap();
        assert_eq!(decoded.bytes, [b'Q'; 273]);
        assert_eq!(decoded.consumed, 6);

        // A 255 count byte extends the literal run by eleven to 266 bytes.
        let mut literal_run = vec![0, 1, 0x01, 255];
        literal_run.extend((0..266).map(|n| n as u8));
        let decoded = decode(&literal_run, 266).unwrap();
        assert_eq!(decoded.bytes, (0..266).map(|n| n as u8).collect::<Vec<_>>());
        assert_eq!(decoded.consumed, 270);
    }

    #[test]
    fn global_decoded_limit_is_preserved() {
        let commands = 241usize;
        let mut source = vec![0, commands as u8];
        for group in 0..commands.div_ceil(4) {
            source.push(0xff);
            let group_commands = (commands - group * 4).min(4);
            for _ in 0..group_commands {
                source.extend_from_slice(&[0, 0, 255]);
            }
        }
        let result = decode_with_history(&source, b"Q", usize::MAX);
        match result {
            Err(Error::ResourceLimit {
                requested, limit, ..
            }) => assert_eq!((requested, limit), (65_793, 65_536)),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn explicit_history_suffix_and_missing_history_refusal() {
        let source = [0, 1, 0x03, 0xff, 0x1f]; // distance 4096, length 3
        let history: Vec<u8> = (0..4097).map(|n| n as u8).collect();
        assert_eq!(
            decode(&source, 3).unwrap_err(),
            Error::UnsupportedDialect {
                family: "counted LSB LZ",
                dialect: "undefined pre-output history",
            }
        );
        assert_eq!(
            decode_with_history(&source, &history, 3).unwrap().bytes,
            [1, 2, 3]
        );
        assert!(decode_with_history(&source, &history[2..], 3).is_err());
    }

    #[test]
    fn truncated_inputs_and_output_budget_are_errors() {
        for source in [
            &[][..],
            &[0][..],
            &[0, 1][..],
            &[0, 1, 0][..],
            &[0, 1, 1][..],
        ] {
            assert!(decode(source, 32).is_err(), "{source:?}");
        }
        assert!(matches!(
            decode(&[0, 1, 0x01, 0], 10),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(decode(&[0, 1, 0x01], 32).is_err());
        assert!(decode(&[0, 1, 0x01, 0], 11).is_err());
        assert!(decode(&[0, 1, 0x03], 32).is_err());
        assert!(decode(&[0, 1, 0x03, 0], 32).is_err());
        assert!(decode(&[0, 1, 0x03, 0, 0], 32).is_err());
    }

    #[test]
    fn encode_round_trips_literals_runs_matches_and_max_size() {
        let mut lcg = 0x9e37_79b9_u32;
        let high_entropy: Vec<u8> = (0..4096)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 24) as u8
            })
            .collect();
        let repeated = vec![0x5c; 2048];
        for sample in [
            b"".as_slice(),
            b"X",
            b"0123456789",
            b"0123456789ABCDEF",
            &repeated,
            &high_entropy,
        ] {
            let enc = encode(sample).unwrap();
            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
        assert!(encode(&repeated).unwrap().len() < 64);
        // Full MAX_DECODED high-entropy buffer must stay within u16 command count.
        let mut lcg2 = 0x1357_9bdf_u32;
        let max_buf: Vec<u8> = (0..MAX_DECODED)
            .map(|_| {
                lcg2 = lcg2.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg2 >> 24) as u8
            })
            .collect();
        let enc_max = encode(&max_buf).unwrap();
        let dec_max = decode(&enc_max, MAX_DECODED).unwrap();
        assert_eq!(dec_max.bytes, max_buf);
        assert_eq!(dec_max.consumed, enc_max.len());
    }
}
