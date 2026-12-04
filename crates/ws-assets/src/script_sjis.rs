//! Parameterized bytecode-interleaved Shift-JIS script codec (`ws.text.script-sjis`).
//!
//! Decodes Shift-JIS dialogue runs interleaved with script VM control opcodes
//! and terminators into readable UTF-8 text while preserving exact byte-faithful
//! round-trip encoding via `<0xXX>` control tokens and configurable line breaks.
use crate::malformed;
use crate::map::{Asset, Codec, Kind};
use formatkit_core::text::{decode_cp932, encode_cp932, is_shift_jis_lead};
use formatkit_core::Result;
use ws_text::{DecodedText, TextToken};

/// Maximum payload size accepted for a `ws.text.script-sjis` asset (1 MiB).
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;
/// Default minimum byte length of a contiguous Shift-JIS dialogue run.
pub const DEFAULT_MIN_RUN: usize = 4;

const MAX_SEQ_LEN: usize = 8;
const MAX_TERMINATORS: usize = 32;

/// Decoding and encoding parameters for `ws.text.script-sjis`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSjisParams<'a> {
    /// Byte sequence rendered as `\n` and re-encoded from `\n`.
    pub line_break: Option<&'a [u8]>,
    /// Terminator byte sequences (default `[0x00]` when absent).
    pub terminators: Option<&'a [Vec<u8>]>,
    /// Minimum contiguous byte length of a genuine Shift-JIS dialogue run.
    pub min_run: usize,
}

impl Default for ScriptSjisParams<'_> {
    fn default() -> Self {
        Self {
            line_break: None,
            terminators: None,
            min_run: DEFAULT_MIN_RUN,
        }
    }
}

/// Whether `asset` uses the built-in `ws.text.script-sjis` format.
pub fn is_script_sjis(asset: &Asset) -> bool {
    asset.kind == Kind::Text && asset.format.text_format.as_deref() == Some("script-sjis")
}

/// Extract [`ScriptSjisParams`] from an asset's `format` block.
pub fn params_for_asset(asset: &Asset) -> ScriptSjisParams<'_> {
    ScriptSjisParams {
        line_break: asset.format.line_break.as_deref(),
        terminators: asset.format.terminators.as_deref(),
        min_run: asset
            .format
            .min_run
            .map_or(DEFAULT_MIN_RUN, |n| n as usize),
    }
}

/// Validate `Format` fields related to `text_format` and `ws.text.script-sjis`.
pub(crate) fn validate_format(asset: &Asset) -> Result<()> {
    let f = &asset.format;
    if let Some(tf) = f.text_format.as_deref() {
        if asset.kind != Kind::Text {
            return Err(malformed(format!(
                "{}: format.text_format only applies to text assets",
                asset.id
            )));
        }
        if !matches!(tf, "charmap" | "script-sjis") {
            return Err(malformed(format!(
                "{}: unsupported format.text_format {tf:?}",
                asset.id
            )));
        }
    }
    let has_script_params =
        f.line_break.is_some() || f.terminators.is_some() || f.min_run.is_some();
    if has_script_params && !is_script_sjis(asset) {
        return Err(malformed(format!(
            "{}: line_break, terminators, and min_run require text_format \"script-sjis\"",
            asset.id
        )));
    }
    if !is_script_sjis(asset) {
        return Ok(());
    }
    if asset.codec == Codec::Raw && asset.length.is_none() {
        return Err(malformed(format!(
            "{}: script-sjis asset requires an explicit length",
            asset.id
        )));
    }
    if let Some(lb) = &f.line_break {
        if lb.is_empty() || lb.len() > MAX_SEQ_LEN {
            return Err(malformed(format!(
                "{}: script-sjis line_break must be 1..={MAX_SEQ_LEN} bytes",
                asset.id
            )));
        }
    }
    if let Some(terms) = &f.terminators {
        if terms.len() > MAX_TERMINATORS {
            return Err(malformed(format!(
                "{}: script-sjis terminators exceeds {MAX_TERMINATORS} entries",
                asset.id
            )));
        }
        for t in terms {
            if t.is_empty() || t.len() > MAX_SEQ_LEN {
                return Err(malformed(format!(
                    "{}: each script-sjis terminator must be 1..={MAX_SEQ_LEN} bytes",
                    asset.id
                )));
            }
        }
    }
    if let Some(mr) = f.min_run {
        if mr < 2 {
            return Err(malformed(format!(
                "{}: script-sjis min_run must be >= 2",
                asset.id
            )));
        }
    }
    Ok(())
}

fn is_kana(c: char) -> bool {
    ('\u{3040}'..='\u{30FF}').contains(&c)
}

fn is_kanji(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn looks_like_hex_token(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && bytes[0] == b'<'
        && bytes[1] == b'0'
        && matches!(bytes[2], b'x' | b'X')
        && bytes[3].is_ascii_hexdigit()
        && bytes[4].is_ascii_hexdigit()
        && bytes[5] == b'>'
}

fn parse_hex_token(s: &str) -> Option<u8> {
    let b = s.as_bytes();
    if !looks_like_hex_token(b) {
        return None;
    }
    u8::from_str_radix(&s[3..5], 16).ok()
}

fn format_hex_bytes(seq: &[u8]) -> String {
    let mut out = String::with_capacity(seq.len() * 6);
    for &b in seq {
        out.push_str(&format!("<0x{b:02X}>"));
    }
    out
}

#[derive(Default)]
struct RunStats {
    valid_runs: usize,
    valid_run_bytes: usize,
    valid_kana_chars: usize,
    valid_kanji_chars: usize,
}

fn flush_run(run_bytes: &mut usize, run_chars: &mut Vec<char>, min_run: usize, stats: &mut RunStats) {
    if *run_bytes >= min_run {
        let start = run_chars
            .iter()
            .position(|&c| c != ' ' && c != '\u{3000}')
            .unwrap_or(run_chars.len());
        let end = run_chars
            .iter()
            .rposition(|&c| c != ' ' && c != '\u{3000}')
            .map_or(0, |p| p + 1);
        let trimmed = if start < end {
            &run_chars[start..end]
        } else {
            &[]
        };
        if is_genuine_dialogue_run(trimmed) {
            let kana = trimmed.iter().filter(|&&c| is_kana(c)).count();
            let kanji = trimmed.iter().filter(|&&c| is_kanji(c)).count();
            stats.valid_runs += 1;
            stats.valid_run_bytes += *run_bytes;
            stats.valid_kana_chars += kana;
            stats.valid_kanji_chars += kanji;
        }
    }
    *run_bytes = 0;
    run_chars.clear();
}

fn is_genuine_dialogue_run(chars: &[char]) -> bool {
    if chars.len() < 2 {
        return false;
    }
    // Reject uniform single-character fill patterns (e.g., repeated 2-byte VRAM fills).
    if chars.len() >= 4 && chars.iter().all(|&c| c == chars[0]) {
        return false;
    }
    if chars.len() >= 6 {
        // 2-pass O(N) Boyer-Moore majority vote: any character appearing in > 85%
        // of positions is strictly a > 50% majority and must be the vote winner.
        let mut candidate = '\0';
        let mut votes = 0usize;
        for &c in chars {
            if votes == 0 {
                candidate = c;
                votes = 1;
            } else if c == candidate {
                votes += 1;
            } else {
                votes -= 1;
            }
        }
        let max_freq = chars.iter().filter(|&&x| x == candidate).count();
        if max_freq * 100 > chars.len() * 85 {
            return false;
        }
    }
    let kana = chars.iter().filter(|&&c| is_kana(c)).count();
    let kanji = chars.iter().filter(|&&c| is_kanji(c)).count();
    if kana + kanji < 2 {
        return false;
    }
    if kana == 0 && kanji < 3 && chars.len() <= 3 {
        return false;
    }
    true
}

fn longest_matching_terminator<'a>(bytes: &[u8], terminators: &'a [Vec<u8>]) -> Option<&'a [u8]> {
    let mut best: Option<&'a [u8]> = None;
    for t in terminators {
        if !t.is_empty() && bytes.starts_with(t) && best.is_none_or(|b| t.len() > b.len()) {
            best = Some(t.as_slice());
        }
    }
    best
}

/// Decode a `ws.text.script-sjis` payload into readable UTF-8 text with
/// `<0xXX>` control tokens and validate that it contains genuine Shift-JIS
/// dialogue runs.
pub fn decode_script_sjis(bytes: &[u8], params: &ScriptSjisParams<'_>) -> Result<DecodedText> {
    if bytes.is_empty() {
        return Err(malformed("script-sjis payload is empty"));
    }
    if bytes.len() > MAX_SCRIPT_BYTES {
        return Err(malformed(format!(
            "script-sjis payload exceeds {MAX_SCRIPT_BYTES} bytes"
        )));
    }
    if params.min_run < 2 {
        return Err(malformed("script-sjis min_run must be >= 2"));
    }
    if let Some(lb) = params.line_break {
        if lb.is_empty() || lb.len() > MAX_SEQ_LEN {
            return Err(malformed(format!(
                "script-sjis line_break must be 1..={MAX_SEQ_LEN} bytes"
            )));
        }
    }

    let default_terms = [vec![0x00u8]];
    let active_terms: &[Vec<u8>] = params.terminators.unwrap_or(&default_terms);

    let mut out_text = String::with_capacity(bytes.len());
    let mut tokens = Vec::with_capacity(bytes.len() / 2 + 1);
    let mut run_bytes = 0usize;
    let mut run_chars = Vec::new();
    let mut stats = RunStats::default();

    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(lb) = params.line_break {
            if bytes[i..].starts_with(lb) {
                flush_run(&mut run_bytes, &mut run_chars, params.min_run, &mut stats);
                out_text.push('\n');
                tokens.push(TextToken {
                    bytes: lb.to_vec(),
                    text: "\n".into(),
                });
                i += lb.len();
                continue;
            }
        }

        if let Some(term) = longest_matching_terminator(&bytes[i..], active_terms) {
            flush_run(&mut run_bytes, &mut run_chars, params.min_run, &mut stats);
            let mut rendered = format_hex_bytes(term);
            if params.line_break.is_none() && i + term.len() < bytes.len() {
                rendered.push('\n');
            }
            out_text.push_str(&rendered);
            tokens.push(TextToken {
                bytes: term.to_vec(),
                text: rendered,
            });
            i += term.len();
            continue;
        }

        let b0 = bytes[i];
        if is_shift_jis_lead(b0) && i + 1 < bytes.len() {
            let pair = &bytes[i..i + 2];
            if let Ok(s) = decode_cp932(pair) {
                if s.chars().count() == 1 && encode_cp932(&s).as_deref() == Ok(pair) {
                    if let Some(ch) = s.chars().next() {
                        run_bytes += 2;
                        run_chars.push(ch);
                        out_text.push_str(&s);
                        tokens.push(TextToken {
                            bytes: pair.to_vec(),
                            text: s,
                        });
                        i += 2;
                        continue;
                    }
                }
            }
        }

        if ((0x20..=0x7E).contains(&b0) || (0xA1..=0xDF).contains(&b0))
            && !(b0 == b'<' && looks_like_hex_token(&bytes[i..]))
        {
            let single = &bytes[i..i + 1];
            if let Ok(s) = decode_cp932(single) {
                if s.chars().count() == 1 && encode_cp932(&s).as_deref() == Ok(single) {
                    if let Some(ch) = s.chars().next() {
                        run_bytes += 1;
                        run_chars.push(ch);
                        out_text.push_str(&s);
                        tokens.push(TextToken {
                            bytes: vec![b0],
                            text: s,
                        });
                        i += 1;
                        continue;
                    }
                }
            }
        }

        flush_run(&mut run_bytes, &mut run_chars, params.min_run, &mut stats);
        let tok = format!("<0x{b0:02X}>");
        out_text.push_str(&tok);
        tokens.push(TextToken {
            bytes: vec![b0],
            text: tok,
        });
        i += 1;
    }
    flush_run(&mut run_bytes, &mut run_chars, params.min_run, &mut stats);

    if stats.valid_runs == 0 {
        return Err(malformed(
            "script-sjis payload contains no genuine Shift-JIS dialogue runs",
        ));
    }
    if bytes.len() >= 128
        && (stats.valid_run_bytes.saturating_mul(100) < bytes.len().saturating_mul(10)
            || stats.valid_kana_chars == 0)
    {
        return Err(malformed(format!(
            "script-sjis payload failed Japanese dialogue density check ({} runs, {}/{} bytes, {} kana, {} kanji)",
            stats.valid_runs,
            stats.valid_run_bytes,
            bytes.len(),
            stats.valid_kana_chars,
            stats.valid_kanji_chars
        )));
    }

    Ok(DecodedText {
        normalized: out_text.clone(),
        text: out_text,
        consumed: bytes.len(),
        terminated: true,
        final_page: 0,
        tokens,
    })
}

/// Encode UTF-8 text with `<0xXX>` control tokens back into raw
/// `ws.text.script-sjis` bytes.
pub fn encode_script_sjis(text: &str, params: &ScriptSjisParams<'_>) -> Result<Vec<u8>> {
    if let Some(lb) = params.line_break {
        if lb.is_empty() || lb.len() > MAX_SEQ_LEN {
            return Err(malformed(format!(
                "script-sjis line_break must be 1..={MAX_SEQ_LEN} bytes"
            )));
        }
    }

    let mut out = Vec::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let first = rest.as_bytes()[0];
        if rest.starts_with("\r\n") {
            if let Some(lb) = params.line_break {
                out.extend_from_slice(lb);
            }
            i += 2;
        } else if first == b'\n' {
            if let Some(lb) = params.line_break {
                out.extend_from_slice(lb);
            }
            i += 1;
        } else if first == b'\r' {
            return Err(malformed(
                "script-sjis text must represent CR as <0x0D> or configured line_break",
            ));
        } else if let Some(byte) = parse_hex_token(rest) {
            out.push(byte);
            i += 6;
        } else {
            let ch = rest
                .chars()
                .next()
                .ok_or_else(|| malformed("unexpected end of script-sjis text"))?;
            let step = ch.len_utf8();
            let encoded = encode_cp932(&rest[..step]).map_err(|e| {
                malformed(format!(
                    "script-sjis cannot encode character {ch:?} as CP932: {e}"
                ))
            })?;
            out.extend_from_slice(&encoded);
            i += step;
        }
        if out.len() > MAX_SCRIPT_BYTES {
            return Err(malformed(format!(
                "encoded script-sjis payload exceeds {MAX_SCRIPT_BYTES} bytes"
            )));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sjis(s: &str) -> Vec<u8> {
        encode_cp932(s).expect("valid CP932 test string")
    }

    #[test]
    fn decode_and_round_trip_with_line_break_and_opcodes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x01, 0x05]); // VM header opcodes
        raw.extend_from_slice(&sjis("こんにちは"));
        raw.extend_from_slice(&[0x0D, 0x0A]); // line_break
        raw.extend_from_slice(&sjis("世界！"));
        raw.extend_from_slice(&[0x1A, 0x1A]); // page terminator
        raw.extend_from_slice(&[0xFE, 0x02]); // trailing VM opcode

        let terms = vec![vec![0x1A, 0x1A]];
        let params = ScriptSjisParams {
            line_break: Some(&[0x0D, 0x0A]),
            terminators: Some(&terms),
            min_run: 4,
        };
        let decoded = decode_script_sjis(&raw, &params).expect("decode");
        assert_eq!(decoded.text, "<0x01><0x05>こんにちは\n世界！<0x1A><0x1A><0xFE><0x02>");
        assert_eq!(decoded.consumed, raw.len());
        assert!(decoded.terminated);

        let reencoded = encode_script_sjis(&decoded.text, &params).expect("encode");
        assert_eq!(reencoded, raw);

        // Edit Japanese dialogue while keeping control tokens intact.
        let edited = decoded.text.replace("こんにちは", "おはよう！");
        let edited_bytes = encode_script_sjis(&edited, &params).expect("encode edit");
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0x01, 0x05]);
        expected.extend_from_slice(&sjis("おはよう！"));
        expected.extend_from_slice(&[0x0D, 0x0A]);
        expected.extend_from_slice(&sjis("世界！"));
        expected.extend_from_slice(&[0x1A, 0x1A, 0xFE, 0x02]);
        assert_eq!(edited_bytes, expected);
    }

    #[test]
    fn default_params_insert_visual_newlines_and_round_trip_exact_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&sjis("アイテム"));
        raw.push(0x00);
        raw.extend_from_slice(&sjis("せつめい"));
        raw.push(0x00);
        raw.extend_from_slice(b"<0x41>"); // literal ASCII matching token syntax

        let params = ScriptSjisParams::default();
        let decoded = decode_script_sjis(&raw, &params).expect("decode");
        assert_eq!(decoded.text, "アイテム<0x00>\nせつめい<0x00>\n<0x3C>0x41>");

        let reencoded = encode_script_sjis(&decoded.text, &params).expect("encode");
        assert_eq!(reencoded, raw);
    }

    #[test]
    fn rejects_garbage_binary_and_repeated_fill_patterns() {
        let params = ScriptSjisParams::default();

        // Empty and zero-filled slices
        assert!(decode_script_sjis(&[], &params).is_err());
        assert!(decode_script_sjis(&[0x00; 64], &params).is_err());

        // Pure ASCII with no Japanese dialogue
        assert!(decode_script_sjis(b"HELLO WORLD 1234567890\x00", &params).is_err());

        // Repeated 2-byte VRAM fill pattern (0x82 0xD9 = 'ほ' repeated)
        let mut vram_fill = Vec::new();
        for _ in 0..96 {
            vram_fill.extend_from_slice(&[0x82, 0xD9]);
        }
        assert!(decode_script_sjis(&vram_fill, &params).is_err());

        // High-entropy deterministic pseudo-random binary blob
        let mut state = 0x1234_5678u32;
        let mut random_blob = Vec::with_capacity(512);
        for _ in 0..512 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            random_blob.push((state >> 24) as u8);
        }
        assert!(decode_script_sjis(&random_blob, &params).is_err());
    }

    #[test]
    fn linear_time_majority_check_on_64k_alternating_input() {
        let input = "AB".repeat(32_768);
        assert_eq!(input.len(), 65_536);
        let chars: Vec<char> = input.chars().collect();
        let start = std::time::Instant::now();
        assert!(!is_genuine_dialogue_run(&chars));
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "is_genuine_dialogue_run took {elapsed:?} on 65,536-byte input"
        );

        let params = ScriptSjisParams::default();
        let start_dec = std::time::Instant::now();
        assert!(decode_script_sjis(input.as_bytes(), &params).is_err());
        let elapsed_dec = start_dec.elapsed();
        assert!(
            elapsed_dec < std::time::Duration::from_millis(250),
            "decode_script_sjis took {elapsed_dec:?} on 65,536-byte input"
        );
    }

    #[test]
    fn encode_normalizes_crlf_line_endings() {
        let params_with_lb = ScriptSjisParams {
            line_break: Some(&[0x0D, 0x0A]),
            terminators: None,
            min_run: 4,
        };
        let crlf_text = "<0x01>こんにちは\r\n世界！<0x00>";
        let lf_text = "<0x01>こんにちは\n世界！<0x00>";
        assert_eq!(
            encode_script_sjis(crlf_text, &params_with_lb).expect("crlf with lb"),
            encode_script_sjis(lf_text, &params_with_lb).expect("lf with lb")
        );

        let params_default = ScriptSjisParams::default();
        let crlf_visual = "アイテム<0x00>\r\nせつめい<0x00>";
        let lf_visual = "アイテム<0x00>\nせつめい<0x00>";
        assert_eq!(
            encode_script_sjis(crlf_visual, &params_default).expect("crlf visual"),
            encode_script_sjis(lf_visual, &params_default).expect("lf visual")
        );

        // Bare CR without LF is still rejected.
        assert!(encode_script_sjis("こんにちは\r世界", &params_with_lb).is_err());
    }
}
