//! Strict JIS X 0208 Shift-JIS decoding matching Python's `shift_jis` codec.
//! Excludes Windows-31J vendor extensions and preserves standard JIS mappings.
use crate::value::bad;
use formatkit_core::text::{
    decode_jis0208_pair, decode_shift_jis_jis0208, decode_shift_jis_jis0208_lossy,
};
use formatkit_core::Result;

pub(crate) fn decode(bytes: &[u8], errors: &str) -> Result<String> {
    match errors {
        "strict" => {
            decode_shift_jis_jis0208(bytes).map_err(|_| bad("invalid shift_jis encoded text"))
        }
        "replace" => Ok(decode_shift_jis_jis0208_lossy(bytes)),
        "ignore" => {
            let mut text = String::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                let lead = bytes[i];
                if lead < 0x80 {
                    text.push(char::from(lead));
                    i += 1;
                    continue;
                }
                if (0xa1..=0xdf).contains(&lead) {
                    text.push(char::from_u32(0xff61 + u32::from(lead - 0xa1)).unwrap());
                    i += 1;
                    continue;
                }
                if let Some(&trail) = bytes.get(i + 1) {
                    if let Some(c) = decode_jis0208_pair(lead, trail) {
                        text.push(c);
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
            Ok(text)
        }
        _ => Err(bad("unsupported text error policy")),
    }
}

/// Decode EUC-JP bytes using the JIS X 0208 table (plus ASCII and SS2 half-width katakana).
pub(crate) fn decode_euc_jp(bytes: &[u8], errors: &str) -> Result<String> {
    if !matches!(errors, "strict" | "replace" | "ignore") {
        return Err(bad("unsupported text error policy"));
    }
    let mut text = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b1 = bytes[i];
        if b1 < 0x80 {
            text.push(char::from(b1));
            i += 1;
            continue;
        }
        if b1 == 0x8e {
            if let Some(&b2) = bytes.get(i + 1) {
                if (0xa1..=0xdf).contains(&b2) {
                    text.push(char::from_u32(0xff61 + u32::from(b2 - 0xa1)).unwrap());
                    i += 2;
                    continue;
                }
            }
        } else if (0xa1..=0xfe).contains(&b1) {
            if let Some(&b2) = bytes.get(i + 1) {
                if (0xa1..=0xfe).contains(&b2) {
                    let j1 = b1 & 0x7f;
                    let j2 = b2 & 0x7f;
                    let row = j1 - 0x21;
                    let s1 = (row >> 1) + if row < 62 { 0x81 } else { 0xc1 };
                    let s2 = if row & 1 == 0 {
                        j2 + if j2 < 0x60 { 0x1f } else { 0x20 }
                    } else {
                        j2 + 0x7e
                    };
                    if let Some(ch) = decode_jis0208_pair(s1, s2) {
                        text.push(ch);
                        i += 2;
                        continue;
                    }
                    match errors {
                        "strict" => return Err(bad("invalid euc_jp encoded text")),
                        "replace" => text.push('\u{fffd}'),
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
            }
        }
        match errors {
            "strict" => return Err(bad("invalid euc_jp encoded text")),
            "replace" => text.push('\u{fffd}'),
            _ => {}
        }
        i += 1;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn euc_jp_decodes_ascii_jis0208_and_halfwidth_katakana() {
        // "A" + U+3000 (0xA1 0xA1) + "あ" (0xA4 0xA2) + "亜" (0xB0 0xA1) + "ｱ" (0x8E 0xB1)
        let bytes = [0x41, 0xa1, 0xa1, 0xa4, 0xa2, 0xb0, 0xa1, 0x8e, 0xb1];
        assert_eq!(decode_euc_jp(&bytes, "strict").unwrap(), "A\u{3000}あ亜ｱ");
        assert!(decode_euc_jp(&[0xff], "strict").is_err());
        assert_eq!(decode_euc_jp(&[0x41, 0xff, 0x42], "replace").unwrap(), "A\u{fffd}B");
        assert_eq!(decode_euc_jp(&[0x41, 0xff, 0x42], "ignore").unwrap(), "AB");
    }
}
