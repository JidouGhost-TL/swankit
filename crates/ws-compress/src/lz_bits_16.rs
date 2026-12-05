//! Interleaved little-endian flag words, consumed least-significant bit first.
//! The next word is fetched immediately after bit 16, before token operands.
use crate::{copy_match, grow, input_size, DecodeOutcome, MAX_DECODED};
use formatkit_core::{
    BitOrder, Error, InterleavedWordReader, InterleavedWordWidth, RefillPolicy, Result,
    InterleavedWordWriter,
};

fn trunc(r: &InterleavedWordReader<'_>, needed: usize) -> Error {
    Error::Truncated {
        offset: r.position(),
        needed,
        available: r.remaining_bytes(),
    }
}

fn read_eager_bit(r: &mut InterleavedWordReader<'_>) -> Result<bool> {
    let bit = r.read_bit().ok_or_else(|| trunc(r, 2))?;
    if r.buffered_control_bits() == 0 {
        return Err(trunc(r, 2));
    }
    Ok(bit)
}

/// Decode one terminated stream, including eagerly read flag words in extent.
pub fn decode(src: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode_with_history(src, &[], max_output)
}

/// Decode with known preceding destination bytes (last 8192 used).
pub fn decode_with_history(src: &[u8], history: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let history = &history[history.len().saturating_sub(8192)..];
    let limit = max_output.min(MAX_DECODED);
    let mut r = InterleavedWordReader::try_new(
        src,
        InterleavedWordWidth::U16Le,
        BitOrder::LsbFirst,
        RefillPolicy::Eager,
    )
    .ok_or(Error::Truncated {
        offset: 0,
        needed: 2,
        available: src.len(),
    })?;
    let mut out = Vec::new();
    loop {
        if read_eager_bit(&mut r)? {
            grow(&out, 1, limit)?;
            let byte = r.read_u8().ok_or_else(|| trunc(&r, 1))?;
            out.push(byte);
            continue;
        }
        let (distance, len) = if read_eager_bit(&mut r)? {
            let word = r.read_u16_le().ok_or_else(|| trunc(&r, 2))?;
            let distance = 8192 - usize::from(word >> 3 & 0x1f00 | word & 0xff);
            let len = if word & 0x700 != 0 {
                usize::from((word >> 8) & 7) + 2
            } else {
                let extra = r.read_u8().ok_or_else(|| trunc(&r, 1))?;
                if extra == 0 {
                    return Ok(DecodeOutcome {
                        bytes: out,
                        consumed: r.position(),
                    });
                }
                usize::from(extra) + 1
            };
            (distance, len)
        } else {
            let a = u32::from(read_eager_bit(&mut r)?);
            let b = u32::from(read_eager_bit(&mut r)?);
            let disp = r.read_u8().ok_or_else(|| trunc(&r, 1))?;
            (256 - usize::from(disp), ((a << 1) | b) as usize + 2)
        };
        copy_match(&mut out, history, distance, len, limit)?;
    }
}

/// Reference-compatible minimum-bit parse with a 512-candidate prefix chain.
/// Ties retain literals, then shortest short match, then shortest long match;
/// equal-length matches retain the most recent candidate. Match operands and
/// the terminator have the same placement as the game's eager flag refill.
pub fn encode(src: &[u8]) -> Result<Vec<u8>> {
    input_size(src)?;
    let n = src.len();
    let mut cost = vec![0usize; n + 1];
    let mut lengths = vec![1usize; n];
    let mut distances = vec![0isize; n];
    let mut head = vec![None; 65536];
    let mut previous = vec![None; n];
    let mut long = vec![(0usize, 0usize); n];
    let mut short = vec![(0usize, 0usize); n];
    for i in 0..n.saturating_sub(1) {
        let key = usize::from(src[i]) << 8 | usize::from(src[i + 1]);
        let mut candidate = head[key];
        let mut visited = 0;
        while let Some(j) = candidate {
            if i - j > 8192 || visited == 512 {
                break;
            }
            let mut len = 0;
            while len < 256 && i + len < n && src[j + len] == src[i + len] {
                len += 1;
            }
            if len > long[i].0 {
                long[i] = (len, i - j);
            }
            if i - j <= 256 && len.min(5) > short[i].0 {
                short[i] = (len.min(5), i - j);
            }
            if long[i].0 == 256 && short[i].0 == 5 {
                break;
            }
            visited += 1;
            candidate = previous[j];
        }
        previous[i] = head[key];
        head[key] = Some(i);
    }
    for i in (0..n).rev() {
        let mut best = cost[i + 1] + 9;
        for len in 2..=short[i].0 {
            let price = cost[i + len] + 12;
            if price < best {
                best = price;
                lengths[i] = len;
                distances[i] = -(short[i].1 as isize);
            }
        }
        for len in 2..=long[i].0 {
            let price = cost[i + len] + if (3..=9).contains(&len) { 18 } else { 26 };
            if price < best {
                best = price;
                lengths[i] = len;
                distances[i] = long[i].1 as isize;
            }
        }
        cost[i] = best;
    }
    let mut w = InterleavedWordWriter::new(
        InterleavedWordWidth::U16Le,
        BitOrder::LsbFirst,
        RefillPolicy::Eager,
    );
    let mut i = 0;
    while i < n {
        let len = lengths[i];
        if len == 1 {
            w.write_bit(true);
            w.write_u8(src[i]);
        } else if distances[i] < 0 {
            w.write_bit(false);
            w.write_bit(false);
            w.write_bit(((len - 2) >> 1) & 1 != 0);
            w.write_bit((len - 2) & 1 != 0);
            w.write_u8((256 - distances[i].unsigned_abs()) as u8);
        } else {
            let field = 8192 - distances[i] as usize;
            w.write_bit(false);
            w.write_bit(true);
            w.write_u8(field as u8);
            if (3..=9).contains(&len) {
                w.write_u8((((field >> 8) << 3) | (len - 2)) as u8);
            } else {
                w.write_u8(((field >> 8) << 3) as u8);
                w.write_u8((len - 1) as u8);
            }
        }
        i += len;
    }
    w.write_bit(false);
    w.write_bit(true);
    w.write_u8(0);
    w.write_u8(0);
    w.write_u8(0);
    Ok(w.into_bytes())
}
