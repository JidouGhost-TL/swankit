//! 2-plane `0xFF 0xFF`-terminated bitplane RLE with a 2-byte `u16_le`
//! 8-byte-aligned compressed-length header.
//!
//! Layout:
//! - 2-byte header: `u16_le padded_len` (8-byte-aligned total stream length:
//!   `(2 + payload_len + 7) & !7`, minimum `6`).
//! - 2 bitplanes back-to-back, each terminated by `0xFF 0xFF`:
//!   - `0x00 <count> <lit[count]>`: emit `count` literal bytes.
//!   - `<count> <value>` (`count != 0`, not `0xFF 0xFF`): repeat `value` `count` times.
//! - Output interleaves Plane 0 (even bytes) and Plane 1 (odd bytes) into 2bpp
//!   planar tiles (`plane0.len() == plane1.len()`).
use crate::{grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Reader, Result, Writer};

fn decode_plane(r: &mut Reader<'_>, max_plane: usize) -> Result<Vec<u8>> {
    let mut plane = Vec::new();
    loop {
        let b0 = r.u8()?;
        let b1 = r.u8()?;
        if b0 == 0xff && b1 == 0xff {
            break;
        }
        if b0 == 0x00 {
            let cnt = usize::from(b1);
            grow(&plane, cnt, max_plane)?;
            plane.extend_from_slice(r.bytes(cnt)?);
        } else {
            let cnt = usize::from(b0);
            grow(&plane, cnt, max_plane)?;
            plane.resize(plane.len() + cnt, b1);
        }
    }
    Ok(plane)
}

fn encode_plane(plane: &[u8], w: &mut Writer) {
    let n = plane.len();
    let mut i = 0usize;
    while i < n {
        let b = plane[i];
        let mut run = 1usize;
        let max_run = if b == 0xff { 254 } else { 255 };
        while i + run < n && run < max_run && plane[i + run] == b {
            run += 1;
        }
        if run >= 3 || (run == 2 && b != 0xff) {
            w.u8(run as u8);
            w.u8(b);
            i += run;
        } else {
            let lit_start = i;
            let mut lit_len = 0usize;
            while i < n && lit_len < 255 {
                let cur = plane[i];
                let mut r = 1usize;
                while i + r < n && r < 3 && plane[i + r] == cur {
                    r += 1;
                }
                if r >= 3 {
                    break;
                }
                i += 1;
                lit_len += 1;
            }
            w.u8(0x00);
            w.u8(lit_len as u8);
            w.bytes(&plane[lit_start..lit_start + lit_len]);
        }
    }
    w.u8(0xff);
    w.u8(0xff);
}

/// Decode a `u16_le`-framed 2-plane `0xFF 0xFF`-terminated bitplane RLE stream.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let limit = max_output.min(MAX_DECODED);
    let mut r = Reader::new(src);
    let padded_len = usize::from(r.u16_le()?);
    if padded_len < 6 {
        return Err(Error::InvalidField {
            what: "planar-rle-len16 padded_len",
            value: padded_len as u64,
        });
    }

    let max_plane = limit / 2;
    let plane0 = decode_plane(&mut r, max_plane)?;
    let plane1 = decode_plane(&mut r, max_plane)?;
    if plane0.len() != plane1.len() {
        return Err(Error::Malformed(format!(
            "planar-rle-len16 plane length mismatch: plane0={} != plane1={}",
            plane0.len(),
            plane1.len()
        )));
    }

    let consumed = r.pos();
    if consumed > padded_len || padded_len - consumed > 7 {
        return Err(Error::InvalidField {
            what: "planar-rle-len16 padded_len mismatch",
            value: padded_len as u64,
        });
    }

    let plane_len = plane0.len();
    let total_out = plane_len * 2;
    grow(&[], total_out, limit)?;
    let mut out = vec![0u8; total_out];
    for i in 0..plane_len {
        out[i * 2] = plane0[i];
        out[i * 2 + 1] = plane1[i];
    }

    Ok(DecodeOutcome {
        bytes: out,
        consumed,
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

/// Deterministic encoder for `u16_le`-framed 2-plane `0xFF 0xFF` bitplane RLE.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    if !src.len().is_multiple_of(2) {
        return Err(Error::InvalidField {
            what: "planar-rle-len16 payload byte length (must be even)",
            value: src.len() as u64,
        });
    }
    input_size(src)?;

    let plane_len = src.len() / 2;
    let p0: Vec<u8> = (0..plane_len).map(|i| src[i * 2]).collect();
    let p1: Vec<u8> = (0..plane_len).map(|i| src[i * 2 + 1]).collect();

    let mut payload = Writer::new();
    encode_plane(&p0, &mut payload);
    encode_plane(&p1, &mut payload);
    let payload_bytes = payload.into_vec();

    let total_len = 2 + payload_bytes.len();
    let padded_len = (total_len + 7) & !7;
    let padded_u16 = u16::try_from(padded_len).map_err(|_| Error::ResourceLimit {
        resource: "planar-rle-len16 padded_len",
        requested: padded_len as u64,
        limit: u64::from(u16::MAX),
    })?;

    let mut out = Writer::new();
    out.u16_le(padded_u16);
    out.bytes(&payload_bytes);
    Ok(out.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_empty_and_2bpp_tile_sheets() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x00; 16],
            vec![0xff; 64],
            (0..256u16)
                .map(|i| if i % 8 < 4 { 0xff } else { (i * 7) as u8 })
                .collect(),
            (0..1536usize)
                .map(|i| ((i * 13 + (i >> 4)) & 0xff) as u8)
                .collect(),
        ];

        for raw in cases {
            let enc = encode(&raw).unwrap();
            let padded = u16::from_le_bytes([enc[0], enc[1]]) as usize;
            assert_eq!(padded % 8, 0);
            assert!(padded >= enc.len() && padded - enc.len() <= 7);

            let dec = decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, raw);
            assert_eq!(dec.consumed, enc.len());
            let dec_h = decode_with_history(&enc, &[0xaa, 0xbb], MAX_DECODED).unwrap();
            assert_eq!(dec_h, dec);
        }
    }

    #[test]
    fn rejects_odd_encode_malformed_headers_mismatched_planes_and_overflow() {
        assert!(matches!(encode(&[0x01]), Err(Error::InvalidField { .. })));
        assert!(matches!(decode(&[], 64), Err(Error::Truncated { .. })));
        // padded_len < 6
        assert!(matches!(
            decode(&[0x04, 0x00, 0xff, 0xff, 0xff, 0xff], 64),
            Err(Error::InvalidField { .. })
        ));
        // plane0 = 4 bytes, plane1 = 2 bytes
        assert!(matches!(
            decode(&[0x10, 0x00, 0x04, 0xaa, 0xff, 0xff, 0x02, 0xbb, 0xff, 0xff], 64),
            Err(Error::Malformed(_))
        ));
        // padded_len mismatch (way too large)
        assert!(matches!(
            decode(&[0x40, 0x00, 0x02, 0xaa, 0xff, 0xff, 0x02, 0xbb, 0xff, 0xff], 64),
            Err(Error::InvalidField { .. })
        ));
        // output limit exceeded
        assert!(matches!(
            decode(&[0x10, 0x00, 0x08, 0xaa, 0xff, 0xff, 0x08, 0xbb, 0xff, 0xff], 8),
            Err(Error::ResourceLimit { .. })
        ));
        // truncated before second sentinel
        assert!(matches!(
            decode(&[0x10, 0x00, 0x04, 0xaa, 0xff, 0xff, 0x04, 0xbb, 0xff], 64),
            Err(Error::Truncated { .. })
        ));
    }
}
