//! LZS2 framing around the MSB-first distance-12/length-4 stream.
use crate::{lzss_msb_distance12, DecodeOutcome};
use formatkit_core::{Error, Reader, Result};

const HEADER_SIZE: usize = 16;

/// Decode one container. The returned extent includes the header and token bytes.
pub fn decode(source: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let mut reader = Reader::new(source);
    if reader.bytes(4)? != b"LZS2" {
        return Err(Error::Malformed("invalid LZS2 signature".into()));
    }
    let decoded_size = usize::from(reader.u16_le()?);
    reader.skip(2)?;
    let stored_size = usize::from(reader.u16_le()?);
    reader.skip(HEADER_SIZE - 10)?;
    let tokens = reader.bytes(stored_size)?;
    let mut result = lzss_msb_distance12::decode(tokens, decoded_size, max_output)?;
    if result.consumed != stored_size {
        return Err(Error::Malformed(format!(
            "LZS2 consumed {} of {stored_size} token bytes",
            result.consumed
        )));
    }
    result.consumed = reader.pos();
    Ok(result)
}

/// Encode one LZS2 container (16-byte header plus MSB-first distance-12/length-4 tokens).
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    let decoded_size = u16::try_from(src.len()).map_err(|_| Error::ResourceLimit {
        resource: "decoded bytes",
        requested: src.len() as u64,
        limit: u64::from(u16::MAX),
    })?;
    let tokens = lzss_msb_distance12::encode(src)?;
    let stored_size = u16::try_from(tokens.len()).map_err(|_| Error::ResourceLimit {
        resource: "encoded bytes",
        requested: tokens.len() as u64,
        limit: u64::from(u16::MAX),
    })?;
    let mut out = Vec::with_capacity(HEADER_SIZE + tokens.len());
    out.extend_from_slice(b"LZS2");
    out.extend_from_slice(&decoded_size.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&stored_size.to_le_bytes());
    out.extend_from_slice(&[0u8; HEADER_SIZE - 10]);
    out.extend_from_slice(&tokens);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_header_consumed_extent_and_output_budget() {
        let mut data = vec![0; HEADER_SIZE];
        data[..4].copy_from_slice(b"LZS2");
        data[4] = 5;
        data[8] = 4;
        data.extend_from_slice(&[0x40, b'A', 3, 0, 0xff]);
        let decoded = decode(&data, 5).unwrap();
        assert_eq!(decoded.bytes, b"AAAAA");
        assert_eq!(decoded.consumed, HEADER_SIZE + 4);
        assert!(decode(&data[..HEADER_SIZE + 3], 5).is_err());
        assert!(decode(&data, 4).is_err());
        data[8] = 5;
        assert!(decode(&data, 5).is_err());
        data[0] = b'X';
        assert!(decode(&data, 5).is_err());
    }

    #[test]
    fn encode_round_trips_empty_short_repeated_high_entropy_and_large() {
        // Empty and short payloads.
        for sample in [
            b"".as_slice(),
            b"A",
            b"AB",
            b"AAA",
            b"ABABA",
            b"0123456789ABCDEF",
        ] {
            let encoded = encode(sample).unwrap();
            let decoded = decode(&encoded, usize::from(u16::MAX)).unwrap();
            assert_eq!(decoded.bytes, sample);
            assert_eq!(decoded.consumed, encoded.len());
        }

        // Repeated patterns (tests overlapping matches and compression ratio).
        let repeated = vec![0x5a; 4096];
        let enc_rep = encode(&repeated).unwrap();
        assert!(enc_rep.len() < repeated.len() / 4);
        let dec_rep = decode(&enc_rep, repeated.len()).unwrap();
        assert_eq!(dec_rep.bytes, repeated);
        assert_eq!(dec_rep.consumed, enc_rep.len());

        // High-entropy pseudo-random buffer (LCG).
        let mut state = 0x1234_5678_u32;
        let high_entropy: Vec<u8> = (0..4096)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        let enc_rand = encode(&high_entropy).unwrap();
        let dec_rand = decode(&enc_rand, high_entropy.len()).unwrap();
        assert_eq!(dec_rand.bytes, high_entropy);
        assert_eq!(dec_rand.consumed, enc_rand.len());

        // Large structured buffer exercising full 12-bit distance window (4096).
        let mut large = Vec::with_capacity(32768);
        for i in 0..32768usize {
            let block = (i / 64) % 19;
            large.push(((i.wrapping_mul(7) + block * 13) & 0xff) as u8);
        }
        let enc_large = encode(&large).unwrap();
        assert!(enc_large.len() < large.len());
        let dec_large = decode(&enc_large, large.len()).unwrap();
        assert_eq!(dec_large.bytes, large);
        assert_eq!(dec_large.consumed, enc_large.len());

        // Rejects inputs larger than the 16-bit header decoded_size field.
        let oversized = vec![0u8; usize::from(u16::MAX) + 1];
        assert!(matches!(
            encode(&oversized),
            Err(Error::ResourceLimit { .. })
        ));
    }
}
