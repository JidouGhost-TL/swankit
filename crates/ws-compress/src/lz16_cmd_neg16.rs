//! 16-bit word-command LZ77 with leading compressed-length header, signed 16-bit
//! negative relative backreferences, and `0x0000` end-of-stream terminator.
//!
//! Stream layout:
//! - Leading `u16_le comp_size`: exact total byte length of the compressed stream,
//!   inclusive of the 2-byte `comp_size` header and the 2-byte `0x0000` terminator
//!   (`comp_size >= 4`, `comp_size <= src.len()`).
//! - Token sequence within `src[2..comp_size]`:
//!   - `cmd: u16_le`:
//!     - `cmd == 0x0000`: end of stream (must land exactly at `comp_size`).
//!     - `(cmd & 0x8000) == 0`: literal run of `cmd` bytes (`1..=32767`).
//!     - `(cmd & 0x8000) != 0`: backreference of `length = cmd & 0x7FFF` (`1..=32767`)
//!       followed by `rel: i16_le` (`-32768..=-1`). Copy `length` bytes byte-by-byte
//!       from `out.len() - (-rel as usize)` (overlapping copy allowed).
use crate::match_finder::HashChain;
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result, Writer};

const MAX_RUN_LEN: usize = 0x7fff;
const MAX_DIST: usize = 32768;

/// Decode a `ws-lz16-cmd-neg16` stream, leaving trailing carrier bytes after `comp_size` unconsumed.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known bytes immediately before the destination (last 32768 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(MAX_DIST)..];
    let limit = max_output.min(MAX_DECODED);

    let mut hdr_reader = Reader::new(src);
    let comp_size = usize::from(hdr_reader.u16_le()?);
    if comp_size < 4 {
        return Err(Error::InvalidField {
            what: "compressed stream length",
            value: comp_size as u64,
        });
    }
    if comp_size > src.len() {
        return Err(Error::Truncated {
            offset: 0,
            needed: comp_size,
            available: src.len(),
        });
    }

    let mut r = Reader::new(&src[..comp_size]);
    let _ = r.u16_le()?;
    let mut out = Vec::with_capacity(comp_size.min(limit));

    loop {
        let cmd = r.u16_le()?;
        if cmd == 0 {
            if r.pos() != comp_size {
                return Err(Error::Malformed(
                    "trailing bytes after 0x0000 terminator within compressed length".into(),
                ));
            }
            break;
        }
        if (cmd & 0x8000) == 0 {
            let count = usize::from(cmd);
            let lits = r.bytes(count)?;
            grow(&out, count, limit)?;
            out.extend_from_slice(lits);
        } else {
            let len = usize::from(cmd & 0x7fff);
            if len == 0 {
                return Err(Error::InvalidField {
                    what: "backreference length",
                    value: 0,
                });
            }
            let rel = r.u16_le()? as i16;
            if rel >= 0 {
                return Err(Error::InvalidField {
                    what: "backreference relative offset",
                    value: u64::from(rel as u16),
                });
            }
            let dist = (-i32::from(rel)) as usize;
            copy_match(&mut out, history, dist, len, limit)?;
        }
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed: comp_size,
    })
}

fn flush_literals(w: &mut Writer, src: &[u8], mut start: usize, end: usize) {
    while start < end {
        let chunk = (end - start).min(MAX_RUN_LEN);
        w.u16_le(chunk as u16);
        w.bytes(&src[start..start + chunk]);
        start += chunk;
    }
}

/// Deterministic greedy encoder emitting a `comp_size`-prefixed, `0x0000`-terminated stream.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let mut w = Writer::new();
    // Placeholder for u16_le comp_size header.
    w.u16_le(0);

    let mut chain = HashChain::new(MAX_DIST);
    let mut i = 0usize;
    let mut lit_start = 0usize;

    while i < src.len() {
        let min_len = if lit_start < i { 6 } else { 4 };
        if let Some((dist, len)) =
            chain.find_best(src, i, min_len, MAX_RUN_LEN, i.min(MAX_DIST))
        {
            flush_literals(&mut w, src, lit_start, i);
            let cmd = 0x8000u16 | (len as u16);
            let rel = (-(dist as i32)) as i16;
            w.u16_le(cmd);
            w.u16_le(rel as u16);
            chain.insert_range3(src, i, len);
            i += len;
            lit_start = i;
        } else {
            chain.insert3(src, i);
            i += 1;
        }
    }

    flush_literals(&mut w, src, lit_start, src.len());
    w.u16_le(0x0000);

    let mut out = w.into_vec();
    if out.len() > usize::from(u16::MAX) {
        return Err(Error::ResourceLimit {
            resource: "encoded bytes",
            requested: out.len() as u64,
            limit: u64::from(u16::MAX),
        });
    }
    let comp_size = (out.len() as u16).to_le_bytes();
    out[0] = comp_size[0];
    out[1] = comp_size[1];
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_literals_matches_rle_and_max_distance() {
        let rle = vec![0x5a; 400];
        let mut max_dist_sample = vec![0u8; MAX_DIST + 16];
        for (i, b) in max_dist_sample[..MAX_DIST].iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37)) ^ (i >> 5)) as u8;
        }
        let head = max_dist_sample[..16].to_vec();
        max_dist_sample[MAX_DIST..].copy_from_slice(&head);

        for sample in [
            b"".as_slice(),
            b"A",
            b"ABCDEFG",
            b"ABABABABABABABABABAB",
            b"0123456789ABCDEF0123456789ABCDEF",
            &rle,
            &max_dist_sample,
        ] {
            let enc = encode(sample).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xff, 0xee, 0xdd, 0xcc]);
            let dec = decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }
    }

    #[test]
    fn decodes_max_negative_offset_minus_32768_and_overlapping_rle() {
        // Overlapping RLE with rel = -1: literal "X", backref len=10, rel=-1, terminator 0x0000.
        // Total size = 2 (hdr) + 2 (lit cmd=1) + 1 ('X') + 2 (backref cmd=0x800a) + 2 (rel=-1) + 2 (eof) = 11.
        let mut stream = Vec::new();
        stream.extend_from_slice(&11u16.to_le_bytes());
        stream.extend_from_slice(&1u16.to_le_bytes());
        stream.push(b'X');
        stream.extend_from_slice(&0x800au16.to_le_bytes());
        stream.extend_from_slice(&(-1i16 as u16).to_le_bytes());
        stream.extend_from_slice(&0u16.to_le_bytes());
        let dec = decode(&stream, 64).unwrap();
        assert_eq!(dec.bytes, vec![b'X'; 11]);
        assert_eq!(dec.consumed, 11);

        // History match with rel = -32768 (i16::MIN).
        let mut history = vec![0u8; MAX_DIST];
        history[0..4].copy_from_slice(b"WSC!");
        let mut hstream = Vec::new();
        hstream.extend_from_slice(&8u16.to_le_bytes());
        hstream.extend_from_slice(&0x8004u16.to_le_bytes());
        hstream.extend_from_slice(&(i16::MIN as u16).to_le_bytes());
        hstream.extend_from_slice(&0u16.to_le_bytes());
        let dec = decode_with_history(&hstream, &history, 64).unwrap();
        assert_eq!(dec.bytes, b"WSC!");
        assert_eq!(dec.consumed, 8);
    }

    #[test]
    fn rejects_invalid_headers_offsets_truncation_and_trailing_inside_length() {
        // Empty / short header
        assert!(decode(&[], 64).is_err());
        assert!(decode(&[4], 64).is_err());
        // comp_size < 4
        assert!(decode(&[0, 0, 0, 0], 64).is_err());
        assert!(decode(&[3, 0, 0, 0], 64).is_err());
        // comp_size > src.len()
        assert!(decode(&[10, 0, 0, 0], 64).is_err());
        // Trailing bytes after 0x0000 inside comp_size
        assert!(decode(&[6, 0, 0, 0, 0, 0], 64).is_err());
        // Backref len == 0 (cmd = 0x8000)
        assert!(decode(&[8, 0, 0x00, 0x80, 0xff, 0xff, 0, 0], 64).is_err());
        // Non-negative relative offset (rel == 0 and rel == +1)
        assert!(decode(&[8, 0, 0x01, 0x80, 0x00, 0x00, 0, 0], 64).is_err());
        assert!(decode(&[8, 0, 0x01, 0x80, 0x01, 0x00, 0, 0], 64).is_err());
        // Distance beyond output
        assert!(decode(&[8, 0, 0x01, 0x80, 0xff, 0xff, 0, 0], 64).is_err());
        // Output limit exceeded
        let enc = encode(b"hello world hello world hello world").unwrap();
        assert!(decode(&enc, 8).is_err());
        // Truncated before comp_size
        assert!(decode(&enc[..enc.len() - 1], 64).is_err());
    }
}
