//! Static 256-symbol LSB-first Huffman codec backed by an external flat
//! `256 x 3`-byte code table.
//!
//! External table format (`768` bytes):
//! - `256` entries indexed by output byte symbol `sym` (`0..=255`).
//! - Each entry is `3` bytes:
//!   - `code: u16_le` (bits `0..bit_len`, LSB-first)
//!   - `bit_len: u8` (`1..=16`)
//! - Codes must be prefix-free and fit within `bit_len` bits.
//!
//! Stream framing:
//! - Bits are read LSB-first from `src` (bit `0` of byte `0` first).
//! - Decoded symbols are emitted until an unescaped `0xFF` terminator byte is
//!   emitted (inclusive).
//! - Escape prefixes `0xD0..=0xEF` and `0xF6` are followed by one additional
//!   Huffman-decoded payload byte (which is emitted verbatim and does not act
//!   as a terminator even if equal to `0xFF`).
//! - The canonical encoder emits `floor(total_bits / 8) + 1` zero-padded bytes
//!   (appending a trailing `0x00` byte when `total_bits % 8 == 0`).

use crate::{grow, DecodeOutcome, MAX_DECODED};
use formatkit_core::{Error, Result};

/// Exact byte length of the external 256-symbol code table (`256 * 3`).
pub const TABLE_BYTES: usize = 256 * 3;

#[derive(Clone, Copy, Default)]
struct TrieNode {
    child: [Option<u16>; 2],
    sym: Option<u8>,
}

struct ParsedTable {
    entries: [(u16, u8); 256],
    trie: Vec<TrieNode>,
}

fn bit_mask(bit_len: u8) -> u16 {
    if bit_len >= 16 {
        u16::MAX
    } else {
        (1u16 << bit_len) - 1
    }
}

fn parse_table(dict: &[u8]) -> Result<ParsedTable> {
    if dict.len() != TABLE_BYTES {
        return Err(Error::InvalidField {
            what: "huffman-lsb-table256 dictionary must be 768 bytes (256 x 3B)",
            value: dict.len() as u64,
        });
    }

    let mut entries = [(0u16, 0u8); 256];
    let mut trie = Vec::with_capacity(512);
    trie.push(TrieNode::default());

    for (sym, entry) in entries.iter_mut().enumerate() {
        let off = sym * 3;
        let code = u16::from_le_bytes([dict[off], dict[off + 1]]);
        let bit_len = dict[off + 2];
        if !(1..=16).contains(&bit_len) {
            return Err(Error::InvalidField {
                what: "huffman-lsb-table256 entry bit_len must be in 1..=16",
                value: u64::from(bit_len),
            });
        }
        if (code & !bit_mask(bit_len)) != 0 {
            return Err(Error::InvalidField {
                what: "huffman-lsb-table256 entry code exceeds bit_len",
                value: u64::from(code),
            });
        }
        *entry = (code, bit_len);

        let mut node_idx = 0usize;
        for b in 0..bit_len {
            if trie[node_idx].sym.is_some() {
                return Err(Error::InvalidField {
                    what: "huffman-lsb-table256 prefix collision in code table",
                    value: sym as u64,
                });
            }
            let bit = usize::from((code >> b) & 1);
            let next_idx = match trie[node_idx].child[bit] {
                Some(idx) => usize::from(idx),
                None => {
                    let idx = u16::try_from(trie.len()).map_err(|_| {
                        Error::Malformed("huffman-lsb-table256 trie exceeded node limit".into())
                    })?;
                    trie.push(TrieNode::default());
                    trie[node_idx].child[bit] = Some(idx);
                    usize::from(idx)
                }
            };
            node_idx = next_idx;
        }

        if trie[node_idx].sym.is_some()
            || trie[node_idx].child[0].is_some()
            || trie[node_idx].child[1].is_some()
        {
            return Err(Error::InvalidField {
                what: "huffman-lsb-table256 duplicate or prefix-colliding code",
                value: sym as u64,
            });
        }
        trie[node_idx].sym = Some(sym as u8);
    }

    Ok(ParsedTable { entries, trie })
}

#[inline]
fn is_two_byte_escape(sym: u8) -> bool {
    (0xd0..=0xef).contains(&sym) || sym == 0xf6
}

fn decode_next_sym(src: &[u8], trie: &[TrieNode], bit_pos: &mut usize) -> Result<u8> {
    let total_bits = src.len().saturating_mul(8);
    let mut node_idx = 0usize;
    loop {
        if let Some(sym) = trie[node_idx].sym {
            return Ok(sym);
        }
        if *bit_pos >= total_bits {
            return Err(Error::Truncated {
                offset: src.len(),
                needed: 1,
                available: 0,
            });
        }
        let bit = usize::from((src[*bit_pos >> 3] >> (*bit_pos & 7)) & 1);
        *bit_pos += 1;
        node_idx = match trie[node_idx].child[bit] {
            Some(idx) => usize::from(idx),
            None => {
                return Err(Error::Malformed(
                    "huffman-lsb-table256 invalid bit sequence".into(),
                ));
            }
        };
    }
}

/// Decode one `0xFF`-terminated `ws-huffman-lsb-table256` stream using an
/// external `768`-byte code table, leaving trailing carrier bytes unconsumed.
pub fn decode(src: &[u8], dict: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    let table = parse_table(dict)?;
    let limit = max_output.min(MAX_DECODED);
    let mut out = Vec::new();
    let mut bit_pos = 0usize;

    loop {
        let sym = decode_next_sym(src, &table.trie, &mut bit_pos)?;
        grow(&out, 1, limit)?;
        out.push(sym);
        if sym == 0xff {
            break;
        }
        if is_two_byte_escape(sym) {
            let arg = decode_next_sym(src, &table.trie, &mut bit_pos)?;
            grow(&out, 1, limit)?;
            out.push(arg);
        }
    }

    let consumed = if bit_pos.is_multiple_of(8) {
        let exact = bit_pos / 8;
        if src.get(exact) == Some(&0) {
            exact + 1
        } else {
            exact
        }
    } else {
        (bit_pos / 8) + 1
    };

    Ok(DecodeOutcome {
        bytes: out,
        consumed,
    })
}

/// Alias for [`decode`] highlighting the external dictionary parameter.
pub fn decode_with_dict(src: &[u8], dict: &[u8], max_output: usize) -> Result<DecodeOutcome> {
    decode(src, dict, max_output)
}

/// Deterministic encoder for `ws-huffman-lsb-table256` using an external
/// `768`-byte code table.
///
/// The input must be a valid framed stream terminating at an unescaped `0xFF`
/// byte (with `0xD0..=0xEF` and `0xF6` each followed by one payload byte).
/// Output length is always `floor(total_bits / 8) + 1` zero-padded bytes.
pub fn encode(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    let table = parse_table(dict)?;

    // Validate stream framing so decode(encode(decoded)) == decoded.
    let mut i = 0usize;
    loop {
        let Some(&sym) = decoded.get(i) else {
            return Err(Error::InvalidField {
                what: "huffman-lsb-table256 input must terminate with 0xFF",
                value: decoded.len() as u64,
            });
        };
        i += 1;
        if sym == 0xff {
            if i != decoded.len() {
                return Err(Error::InvalidField {
                    what: "huffman-lsb-table256 input has trailing bytes after 0xFF terminator",
                    value: (decoded.len() - i) as u64,
                });
            }
            break;
        }
        if is_two_byte_escape(sym) {
            if i >= decoded.len() {
                return Err(Error::InvalidField {
                    what: "huffman-lsb-table256 truncated 2-byte escape sequence",
                    value: u64::from(sym),
                });
            }
            i += 1;
        }
    }

    let mut bit_pos = 0usize;
    let mut out = Vec::with_capacity(decoded.len() + 1);
    for &sym in decoded {
        let (code, bit_len) = table.entries[usize::from(sym)];
        for b in 0..bit_len {
            let byte_idx = bit_pos >> 3;
            if byte_idx >= out.len() {
                out.push(0);
            }
            if ((code >> b) & 1) != 0 {
                out[byte_idx] |= 1u8 << (bit_pos & 7);
            }
            bit_pos += 1;
        }
    }

    let target_len = (bit_pos / 8) + 1;
    if out.len() < target_len {
        out.resize(target_len, 0);
    }
    Ok(out)
}

/// Alias for [`encode`] highlighting the external dictionary parameter.
pub fn encode_with_dict(decoded: &[u8], dict: &[u8]) -> Result<Vec<u8>> {
    encode(decoded, dict)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a valid complete 256-symbol fixed 8-bit table (identity codes)
    /// and a variable-length complete prefix-free table for testing.
    fn identity_table() -> Vec<u8> {
        let mut dict = Vec::with_capacity(TABLE_BYTES);
        for sym in 0..256u16 {
            dict.extend_from_slice(&sym.to_le_bytes());
            dict.push(8);
        }
        dict
    }

    fn variable_table() -> Vec<u8> {
        // Complete Kraft-sum-1 prefix-free table:
        // - sym 0xFF: 4-bit code 0b0000 (1/16)
        // - sym 0x00..=0x0E (15 syms): 5-bit codes with low 4 bits = 1..=15, bit4 = 0 (15/32)
        // - remaining 240 syms: 9-bit codes with low 4 bits = 1..=15, bit4 = 1, high 4 bits = 0..=15 (240/512 = 15/32)
        // Sum = 1/16 + 15/32 + 15/32 = 1.0.
        let mut dict = vec![0u8; TABLE_BYTES];
        let mut set = |sym: usize, code: u16, blen: u8| {
            dict[sym * 3..sym * 3 + 2].copy_from_slice(&code.to_le_bytes());
            dict[sym * 3 + 2] = blen;
        };
        set(0xff, 0, 4);
        for s in 0..15usize {
            set(s, (s as u16) + 1, 5);
        }
        let mut next_sym = 15usize;
        for low in 1..=15u16 {
            for hi in 0..16u16 {
                let code = low | (1u16 << 4) | (hi << 5);
                set(next_sym, code, 9);
                next_sym += 1;
            }
        }
        assert_eq!(next_sym, 255);
        dict
    }

    #[test]
    fn roundtrips_variable_codes_escapes_and_exact_padding() {
        let dict = variable_table();
        for sample in [
            vec![0xff],                                       // 4 bits -> 1 byte
            vec![0x00, 0x01, 0x02, 0xff],                     // 19 bits -> 3 bytes
            vec![0x00, 0x01, 0x02, 0x03, 0xff],               // 24 bits (%8==0) -> 4 bytes (trailing 0x00)
            vec![0xd0, 0xff, 0xef, 0xff, 0xf6, 0xff, 0xff],   // escaped 0xFF payloads + final terminator
            vec![0x01, 0x20, 0xd5, 0x42, 0xf0, 0xf6, 0x00, 0xff],
        ] {
            let enc = encode_with_dict(&sample, &dict).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
            let dec = decode_with_dict(&padded, &dict, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, sample);
            assert_eq!(dec.consumed, enc.len());
        }

        // Verify exact (bit_pos / 8) + 1 trailing zero byte when total_bits % 8 == 0.
        let id_dict = identity_table();
        let enc = encode_with_dict(&[0x12, 0x34, 0xff], &id_dict).unwrap();
        assert_eq!(enc, vec![0x12, 0x34, 0xff, 0x00]);
        let dec = decode_with_dict(&enc, &id_dict, MAX_DECODED).unwrap();
        assert_eq!(dec.bytes, vec![0x12, 0x34, 0xff]);
        assert_eq!(dec.consumed, 4);
    }

    #[test]
    fn rejects_invalid_tables_framing_truncation_and_limits() {
        let dict = variable_table();
        // Wrong dictionary length
        assert!(decode(&[0x00], &dict[..767], MAX_DECODED).is_err());
        assert!(encode(&[0xff], &dict[..100]).is_err());

        // Invalid bit_len == 0 or > 16
        let mut bad_len = identity_table();
        bad_len[2] = 0;
        assert!(decode(&[0xff], &bad_len, MAX_DECODED).is_err());
        bad_len[2] = 17;
        assert!(decode(&[0xff], &bad_len, MAX_DECODED).is_err());

        // Code exceeds bit_len
        let mut bad_code = identity_table();
        bad_code[0] = 0xff;
        bad_code[1] = 0x01;
        bad_code[2] = 8;
        assert!(decode(&[0xff], &bad_code, MAX_DECODED).is_err());

        // Prefix collision (duplicate code)
        let mut bad_dup = identity_table();
        bad_dup[3] = 0;
        bad_dup[4] = 0;
        bad_dup[5] = 8;
        assert!(decode(&[0xff], &bad_dup, MAX_DECODED).is_err());

        // Encode framing checks
        assert!(encode(&[], &dict).is_err());
        assert!(encode(&[0x01, 0x02], &dict).is_err());
        assert!(encode(&[0xff, 0x01], &dict).is_err());
        assert!(encode(&[0xd0, 0xff], &dict).is_err()); // 0xFF consumed by 0xD0 escape
        assert!(encode(&[0xf6], &dict).is_err());

        // Truncated bitstream & output cap
        assert!(decode(&[], &dict, MAX_DECODED).is_err());
        let enc = encode(&[0x00, 0x01, 0x02, 0xff], &dict).unwrap();
        assert!(decode(&enc, &dict, 2).is_err());
    }
}
