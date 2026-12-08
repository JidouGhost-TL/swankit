//! Exhaustive 65-codec round-trip and adversarial edge-case test suite.
//!
//! Covers every codec in `ws_compress::catalog::FORMATS` (65/65):
//! - Empty (`&[]`), 1-byte, 2-byte, and odd-length inputs
//! - All-`0x00` (512 B) and all-`0xFF` (512 B)
//! - Alternating pattern (512 B) and deterministic PRNG (4 KiB)
//! - Truncated encoded streams at every prefix `0..min(encoded.len(), 64)` (0 panics)
//! - Max-output cap enforcement (`max_output = 8` on a 512 B stream must return `Err`)

use formatkit_core::Result;
use ws_compress::{
    byte_lzss_ring8, catalog, counted_word_lz, dict16_rle, dpcm_4bit_nibble, dpcm_4bit_sm,
    dpcm_6bit, flag16_distance11, huffman_lsb_table256, huffman_static, lz16_cmd_neg16, lz44,
    lz77_var8_msb, lz_bit8_msb, lz_bits_16, lz_cmd8_d12_zero, lz_command16_lsb, lz_rle_7f,
    lz_rle_pat, lz_tile_7b, lz_u8_zero, lz_word16_msb, lz_word_counted, lzs2, lzss_11_5,
    lzss_11_5_direct, lzss_12, lzss_12_4_msb, lzss_12_ext, lzss_bandai_g, lzss_be_units,
    lzss_msb_distance12, lzss_ring16, lzss_token_be, lzss_token_be_msb11, lzss_u16_zero,
    lzss_u8_neg12_zero, map_pair24_rle, map_row_rle, map_word16_rle, mask16_fill, nibble_eg1_rle,
    nibble_lzss_ring8, nibble_word_rle, okumura, planar_rle, planar_rle_len16, rle16_bit15,
    rle2_double_byte, rle_77ee, rle_bit7_ff, rle_lz4_cmd, rle_pcm_00, rle_word_7b, rowdict_rle,
    strided_rle, tile_2x2_bits, tile_xor_pack, tiledict_rle, tilemap_2bit, tilemap_word_rle,
    unary16_lz_rle_inc, wave_4bit_packed, word_rle_00, word_rle_flag, zero_rle16, BitOrder,
    DecodeOutcome, MAX_DECODED, MAX_STREAM_DECODED,
};

fn prng_bytes(len: usize, mut state: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let val = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        out.push((val >> 56) as u8);
    }
    out
}

fn alternating_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| if i % 2 == 0 { 0xAA } else { 0x55 })
        .collect()
}

fn adversarial_payloads() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty", vec![]),
        ("1-byte", vec![0x42]),
        ("2-byte", vec![0x12, 0x34]),
        ("odd-7", vec![0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD]),
        ("all-0x00-512", vec![0x00; 512]),
        ("all-0xFF-512", vec![0xFF; 512]),
        ("alternating-512", alternating_bytes(512)),
        ("prng-4k", prng_bytes(4096, 0xCAFE_BABE_1234_5678)),
    ]
}

fn check_truncation_no_panic<F>(name: &str, encoded: &[u8], mut decode_fn: F)
where
    F: FnMut(&[u8], usize) -> Result<DecodeOutcome>,
{
    let cap = encoded.len().min(64);
    for prefix in 0..cap {
        let _ = decode_fn(&encoded[..prefix], MAX_DECODED);
    }
    // Also verify empty input never panics even if encoded was empty.
    let _ = decode_fn(&[], MAX_DECODED);
    let _ = name;
}

fn check_max_output_cap<F>(name: &str, encoded_512: &[u8], mut decode_fn: F)
where
    F: FnMut(&[u8], usize) -> Result<DecodeOutcome>,
{
    let res = decode_fn(encoded_512, 8);
    assert!(
        res.is_err(),
        "{name}: expected Err when max_output=8 on 512 B stream, got Ok({} bytes)",
        res.map(|d| d.bytes.len()).unwrap_or(0)
    );
}

/// Test a lossless self-framing codec with `encode(&[u8]) -> Result<Vec<u8>>`
/// and `decode(&[u8], usize) -> Result<DecodeOutcome>`.
fn run_standard_codec<E, D>(name: &str, encode: E, decode: D, max_limit: usize)
where
    E: Fn(&[u8]) -> Result<Vec<u8>>,
    D: Fn(&[u8], usize) -> Result<DecodeOutcome>,
{
    let mut encoded_512 = None;
    for (label, payload) in adversarial_payloads() {
        match encode(&payload) {
            Ok(enc) => {
                let dec = decode(&enc, max_limit).unwrap_or_else(|e| {
                    panic!("{name} [{label}]: decode failed after encode: {e:?}")
                });
                assert_eq!(dec.bytes, payload, "{name} [{label}]: round-trip mismatch");
                if label == "alternating-512" {
                    encoded_512 = Some(enc);
                } else {
                    check_truncation_no_panic(name, &enc, &decode);
                }
            }
            Err(_) => {
                // Alignment-restricted codecs (e.g. even/word/tile-aligned) may cleanly
                // reject odd or non-aligned inputs, but must never reject 512 B / 4 KiB.
                assert!(
                    payload.len() < 512,
                    "{name} [{label}]: unexpectedly rejected {}-byte payload",
                    payload.len()
                );
            }
        }
    }
    let enc_512 = encoded_512.unwrap_or_else(|| panic!("{name}: missing 512 B encoded stream"));
    check_truncation_no_panic(name, &enc_512, &decode);
    check_max_output_cap(name, &enc_512, &decode);
}

/// Build a valid 16-symbol static Huffman tree for symbols `0x00, 0x11, ..., 0xFF`.
fn build_huffman_16_tree() -> Vec<u8> {
    // Recursive builder for a balanced binary tree over `symbols`.
    fn emit(symbols: &[u8], out: &mut Vec<u8>) {
        if symbols.len() == 1 {
            out.push(0);
            out.push(symbols[0]);
            return;
        }
        let mid = symbols.len() / 2;
        let mut left = Vec::new();
        let mut right = Vec::new();
        emit(&symbols[..mid], &mut left);
        emit(&symbols[mid..], &mut right);

        let left_is_leaf = mid == 1;
        let right_is_leaf = symbols.len() - mid == 1;
        match (left_is_leaf, right_is_leaf) {
            (true, true) => {
                out.extend_from_slice(&left);
                out.extend_from_slice(&right);
            }
            (true, false) => {
                // Left is leaf (2 bytes), right is internal (1 byte offset = 1 to right subtree)
                out.extend_from_slice(&left);
                out.push(1);
                out.extend_from_slice(&right);
            }
            (false, true) => {
                // Left is internal (1 byte offset = 3 past left-offset + right-leaf), right is leaf (2 bytes)
                out.push(3);
                out.extend_from_slice(&right);
                out.extend_from_slice(&left);
            }
            (false, false) => {
                // Left offset byte at 0 -> jumps +2 to left subtree
                // Right offset byte at 1 -> jumps +(1 + left.len()) to right subtree
                out.push(2);
                let right_rel = u8::try_from(1 + left.len()).expect("subtree fits in u8");
                out.push(right_rel);
                out.extend_from_slice(&left);
                out.extend_from_slice(&right);
            }
        }
    }
    let symbols: Vec<u8> = (0u8..16).map(|i| (i << 4) | i).collect();
    let mut tree = Vec::new();
    emit(&symbols, &mut tree);
    tree
}

/// Synthetic literal encoders for the 7 decode-only codecs so they get the same
/// exhaustive input, truncation, and max_output cap coverage.
fn encode_flag16_distance11_literal(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + data.len() + (data.len() / 16 + 1) * 2);
    out.push(1); // compressed mode (tests flag-word path too)
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    for chunk in data.chunks(16) {
        out.extend_from_slice(&0u16.to_le_bytes()); // all 16 bits zero = literals
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_lz_command16_lsb_literal(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + data.len() + data.len() / 8 + 1);
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    for chunk in data.chunks(8) {
        out.push(0); // 8 zero flag bits = 8 literal commands
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_lzss_msb_distance12_literal(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 8 + 1);
    for chunk in data.chunks(8) {
        out.push(0); // 0 = literal
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_lzs2_literal(data: &[u8]) -> Vec<u8> {
    let tokens = encode_lzss_msb_distance12_literal(data);
    let mut out = vec![0u8; 16];
    out[..4].copy_from_slice(b"LZS2");
    out[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
    out[8..10].copy_from_slice(&(tokens.len() as u16).to_le_bytes());
    out.extend_from_slice(&tokens);
    out
}

fn encode_lzss_12_ext_literal(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 8 + 1);
    for chunk in data.chunks(8) {
        out.push(0); // 0 = literal
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_lzss_be_units_literal(data: &[u8]) -> Vec<u8> {
    assert!(data.len().is_multiple_of(16) && !data.is_empty());
    let units = (data.len() / 16) as u16;
    let mut out = Vec::with_capacity(2 + data.len() + data.len() / 8);
    out.extend_from_slice(&units.to_be_bytes());
    for chunk in data.chunks(8) {
        out.push(0xFF); // 1 = literal
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_mask16_fill_literal(data: &[u8]) -> Vec<u8> {
    assert!(data.len().is_multiple_of(16) && !data.is_empty());
    let groups = u8::try_from(data.len() / 16).expect("<= 255 groups");
    let mut out = Vec::with_capacity(1 + groups as usize * 19);
    out.push(groups);
    for chunk in data.chunks_exact(16) {
        out.push(0x00); // fill byte
        out.extend_from_slice(&0u16.to_le_bytes()); // all clear = all literals
        out.extend_from_slice(chunk);
    }
    out
}

#[test]
fn exhaustive_all_45_codecs_roundtrip_truncation_and_cap() {
    let mut tested: Vec<&'static str> = Vec::new();

    // --- Group 1: Standard lossless self-framing codecs (24 codecs) ---
    type EncodeFn = fn(&[u8]) -> Result<Vec<u8>>;
    type DecodeFn = fn(&[u8], usize) -> Result<DecodeOutcome>;
    let standard_codecs: Vec<(&'static str, EncodeFn, DecodeFn, usize)> = vec![
        (
            "ws-byte-lzss-ring8",
            byte_lzss_ring8::encode,
            byte_lzss_ring8::decode,
            MAX_DECODED,
        ),
        (
            "ws-counted-word-lz",
            counted_word_lz::encode,
            counted_word_lz::decode,
            MAX_DECODED,
        ),
        (
            "ws-dict16-rle",
            dict16_rle::encode,
            dict16_rle::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-bits-16",
            lz_bits_16::encode,
            lz_bits_16::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-rle-7f",
            lz_rle_7f::encode,
            lz_rle_7f::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-tile-7b",
            lz_tile_7b::encode,
            lz_tile_7b::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-u8-zero",
            lz_u8_zero::encode,
            lz_u8_zero::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-word16-msb",
            lz_word16_msb::encode,
            lz_word16_msb::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-word-counted",
            lz_word_counted::encode,
            lz_word_counted::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-11-5",
            lzss_11_5::encode,
            lzss_11_5::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-11-5-direct",
            lzss_11_5_direct::encode,
            lzss_11_5_direct::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-12-4-msb",
            lzss_12_4_msb::encode,
            lzss_12_4_msb::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-bandai-g",
            lzss_bandai_g::encode,
            lzss_bandai_g::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-token-be",
            lzss_token_be::encode,
            lzss_token_be::decode,
            MAX_DECODED,
        ),
        (
            "ws-lzss-u16-zero",
            lzss_u16_zero::encode,
            lzss_u16_zero::decode,
            MAX_DECODED,
        ),
        (
            "ws-nibble-lzss-ring8",
            nibble_lzss_ring8::encode,
            nibble_lzss_ring8::decode,
            MAX_DECODED,
        ),
        (
            "ws-rle16-bit15",
            rle16_bit15::encode,
            rle16_bit15::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-rle-77ee",
            rle_77ee::encode,
            rle_77ee::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-rle-lz4-cmd",
            rle_lz4_cmd::encode,
            rle_lz4_cmd::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-rle-pcm-00",
            rle_pcm_00::encode,
            rle_pcm_00::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-rle-word-7b",
            rle_word_7b::encode,
            rle_word_7b::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-tile-xor-pack",
            tile_xor_pack::encode,
            tile_xor_pack::decode,
            MAX_DECODED,
        ),
        (
            "ws-word-rle-flag",
            word_rle_flag::encode,
            word_rle_flag::decode,
            MAX_DECODED,
        ),
        (
            "ws-zero-rle16",
            zero_rle16::encode,
            zero_rle16::decode,
            MAX_STREAM_DECODED,
        ),
        (
            "ws-lzss-u8-neg12-zero",
            lzss_u8_neg12_zero::encode,
            lzss_u8_neg12_zero::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-bit8-msb",
            lz_bit8_msb::encode,
            lz_bit8_msb::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz16-cmd-neg16",
            lz16_cmd_neg16::encode,
            lz16_cmd_neg16::decode,
            MAX_DECODED,
        ),
        (
            "ws-lz-cmd8-d12-zero",
            lz_cmd8_d12_zero::encode,
            lz_cmd8_d12_zero::decode,
            MAX_DECODED,
        ),
        (
            "ws-nibble-eg1-rle",
            nibble_eg1_rle::encode,
            nibble_eg1_rle::decode,
            MAX_DECODED,
        ),
    ];
    for (name, enc, dec, limit) in standard_codecs {
        run_standard_codec(name, enc, dec, limit);
        tested.push(name);
    }

    // --- Group 2: Lossless codecs with extra encode/decode parameters (10 codecs) ---

    // 25. ws-lz44 (decode takes Option<usize>)
    {
        let name = "ws-lz44";
        run_standard_codec(
            name,
            lz44::encode,
            |s, m| lz44::decode(s, None, m),
            MAX_DECODED,
        );
        tested.push(name);
    }

    // 25b. ws-lzss-ring16 (decode takes Option<usize>)
    {
        let name = "ws-lzss-ring16";
        run_standard_codec(
            name,
            lzss_ring16::encode,
            |s, m| lzss_ring16::decode(s, None, m),
            MAX_DECODED,
        );
        for (case_name, data) in adversarial_payloads() {
            let enc = lzss_ring16::encode(&data).unwrap();
            let dec = lzss_ring16::decode(&enc, Some(data.len()), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, data, "{name} sized roundtrip: {case_name}");
            assert_eq!(
                dec.consumed,
                enc.len(),
                "{name} sized consumed: {case_name}"
            );
        }
        tested.push(name);
    }

    // 26. ws-word-rle-00 (decode takes Option<usize>)
    {
        let name = "ws-word-rle-00";
        run_standard_codec(
            name,
            word_rle_00::encode,
            |s, m| word_rle_00::decode(s, None, m),
            MAX_STREAM_DECODED,
        );
        tested.push(name);
    }

    // 27. ws-lzss-12 (decode takes decoded_size)
    {
        let name = "ws-lzss-12";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = lzss_12::encode(&payload).unwrap();
            let dec = lzss_12::decode(&enc, payload.len(), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| lzss_12::decode(s, payload.len(), m));
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| lzss_12::decode(s, 512, m));
        tested.push(name);
    }

    // 28. ws-lz-rle-pat (decode takes decoded_size)
    {
        let name = "ws-lz-rle-pat";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = lz_rle_pat::encode(&payload).unwrap();
            let dec = lz_rle_pat::decode(&enc, payload.len(), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| lz_rle_pat::decode(s, payload.len(), m));
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            lz_rle_pat::decode(s, 512, m)
        });
        tested.push(name);
    }

    // 29. ws-okumura-lzss (encode/decode take BitOrder, fill, decoded_size)
    {
        let name = "ws-okumura-lzss";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = okumura::encode(&payload, BitOrder::LsbFirst, 0x00);
            let dec = okumura::decode(&enc, payload.len(), BitOrder::LsbFirst, 0x00, MAX_DECODED)
                .unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                okumura::decode(s, payload.len(), BitOrder::LsbFirst, 0x00, m)
            });
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            okumura::decode(s, 512, BitOrder::LsbFirst, 0x00, m)
        });
        tested.push(name);
    }

    // 30. ws-planar-rle (tile-structured: width_tiles * height_tiles * bpp * 8 bytes)
    {
        let name = "ws-planar-rle";
        // 16 tiles at 4bpp = 512 B; 128 tiles at 4bpp = 4096 B
        let cases: Vec<(&str, u8, u8, u8, Vec<u8>)> = vec![
            ("all-0x00-512", 4, 4, 4, vec![0x00; 512]),
            ("all-0xFF-512", 4, 4, 4, vec![0xFF; 512]),
            ("alternating-512", 4, 4, 4, alternating_bytes(512)),
            ("prng-4k", 16, 8, 4, prng_bytes(4096, 0x1111_2222_3333_4444)),
        ];
        let mut enc_512 = None;
        for (label, w, h, bpp, payload) in cases {
            let enc = planar_rle::encode(&payload, 0, w, h, bpp).unwrap();
            let dec = planar_rle::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, planar_rle::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        // Edge inputs must not panic
        for bad in [&[][..], &[0x42], &[0x12, 0x34], &[1, 2, 3, 4, 5, 6, 7]] {
            let _ = planar_rle::encode(bad, 0, 1, 1, 4);
            let _ = planar_rle::decode(bad, MAX_DECODED);
        }
        check_max_output_cap(name, &enc_512.unwrap(), planar_rle::decode);
        tested.push(name);
    }

    // 31. ws-rle2-double-byte (planes = 1..=4)
    {
        let name = "ws-rle2-double-byte";
        run_standard_codec(
            name,
            |p| rle2_double_byte::encode(p, 1),
            |s, m| rle2_double_byte::decode(s, 1, m),
            MAX_DECODED,
        );
        // Also test 2-plane mode on 512 B
        let alt = alternating_bytes(512);
        let enc2 = rle2_double_byte::encode(&alt, 2).unwrap();
        assert_eq!(
            rle2_double_byte::decode(&enc2, 2, MAX_DECODED)
                .unwrap()
                .bytes,
            alt
        );
        check_truncation_no_panic(name, &enc2, |s, m| rle2_double_byte::decode(s, 2, m));
        check_max_output_cap(name, &enc2, |s, m| rle2_double_byte::decode(s, 2, m));
        tested.push(name);
    }

    // 32. ws-strided-rle (planes = 4)
    {
        let name = "ws-strided-rle";
        run_standard_codec(
            name,
            |p| strided_rle::encode(p, 4),
            |s, m| strided_rle::decode(s, 4, m),
            MAX_DECODED,
        );
        tested.push(name);
    }

    // 33. ws-tilemap-2bit (16x16 = 256 words = 512 B; 64x32 = 2048 words = 4096 B)
    {
        let name = "ws-tilemap-2bit";
        let map_512 = |mut data: Vec<u8>| {
            // tilemap-2bit stores 10-bit tile indices + flags (mask to valid u16 entries)
            for pair in data.chunks_exact_mut(2) {
                let w = u16::from_le_bytes([pair[0], pair[1]]) & 0x03FF;
                let le = w.to_le_bytes();
                pair[0] = le[0];
                pair[1] = le[1];
            }
            data
        };
        let cases: Vec<(&str, u8, u8, Vec<u8>)> = vec![
            ("all-0x00-512", 16, 16, vec![0x00; 512]),
            ("all-0xFF-512", 16, 16, map_512(vec![0xFF; 512])),
            ("alternating-512", 16, 16, map_512(alternating_bytes(512))),
            (
                "prng-4k",
                64,
                32,
                map_512(prng_bytes(4096, 0xABCD_EF01_2345_6789)),
            ),
        ];
        let mut enc_512 = None;
        for (label, w, h, payload) in cases {
            let enc = tilemap_2bit::encode(w, h, &payload).unwrap();
            let dec = tilemap_2bit::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, tilemap_2bit::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        for bad in [&[][..], &[0x42], &[0x12, 0x34], &[1, 2, 3, 4, 5, 6, 7]] {
            let _ = tilemap_2bit::encode(1, 1, bad);
            let _ = tilemap_2bit::decode(bad, MAX_DECODED);
        }
        check_max_output_cap(name, &enc_512.unwrap(), tilemap_2bit::decode);
        tested.push(name);
    }

    // 34. ws-huffman-static (external 16-symbol tree)
    {
        let name = "ws-huffman-static";
        let tree = build_huffman_16_tree();
        let quantize = |v: Vec<u8>| -> Vec<u8> {
            v.into_iter()
                .map(|b| {
                    let n = b & 0x0F;
                    (n << 4) | n
                })
                .collect()
        };
        let mut enc_512 = None;
        for (label, raw) in adversarial_payloads() {
            let payload = quantize(raw);
            let enc = huffman_static::encode(&payload, &tree).unwrap();
            let dec =
                huffman_static::decode(&enc, &tree, Some(payload.len()), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                huffman_static::decode(s, &tree, Some(payload.len()), m)
            });
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        let enc_512 = enc_512.unwrap();
        check_max_output_cap(name, &enc_512, |s, m| {
            huffman_static::decode(s, &tree, Some(512), m)
        });
        check_max_output_cap(name, &enc_512, |s, m| {
            huffman_static::decode(s, &tree, None, m)
        });
        tested.push(name);
    }

    // --- Group 3: Lossy / quantized audio codecs (4 codecs) ---

    // 35. ws-dpcm-4bit-nibble
    {
        let name = "ws-dpcm-4bit-nibble";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = dpcm_4bit_nibble::encode(&payload).unwrap();
            let dec = dpcm_4bit_nibble::decode(&enc, MAX_STREAM_DECODED).unwrap();
            assert_eq!(
                dec.bytes.len(),
                payload.len(),
                "{name} [{label}]: length mismatch"
            );
            check_truncation_no_panic(name, &enc, dpcm_4bit_nibble::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), dpcm_4bit_nibble::decode);
        tested.push(name);
    }

    // 36. ws-dpcm-4bit-sm (requires empty or odd sample count)
    {
        let name = "ws-dpcm-4bit-sm";
        let mut enc_513 = None;
        for (label, payload) in adversarial_payloads() {
            match dpcm_4bit_sm::encode(&payload) {
                Ok(enc) => {
                    let dec = dpcm_4bit_sm::decode(&enc, MAX_STREAM_DECODED).unwrap();
                    assert_eq!(dec.bytes.len(), payload.len(), "{name} [{label}]");
                    check_truncation_no_panic(name, &enc, dpcm_4bit_sm::decode);
                }
                Err(_) => {
                    // Must reject non-empty even sample counts cleanly
                    assert!(!payload.is_empty() && payload.len() % 2 == 0);
                }
            }
            if label == "alternating-512" {
                let mut odd = payload;
                odd.push(0xAA);
                let enc = dpcm_4bit_sm::encode(&odd).unwrap();
                let dec = dpcm_4bit_sm::decode(&enc, MAX_STREAM_DECODED).unwrap();
                assert_eq!(dec.bytes.len(), odd.len());
                check_truncation_no_panic(name, &enc, dpcm_4bit_sm::decode);
                enc_513 = Some(enc);
            }
        }
        // Also test 4097 B PRNG
        let prng_odd = prng_bytes(4097, 0x5555_6666_7777_8888);
        let enc_4k = dpcm_4bit_sm::encode(&prng_odd).unwrap();
        assert_eq!(
            dpcm_4bit_sm::decode(&enc_4k, MAX_STREAM_DECODED)
                .unwrap()
                .bytes
                .len(),
            4097
        );
        check_max_output_cap(name, &enc_513.unwrap(), dpcm_4bit_sm::decode);
        tested.push(name);
    }

    // 37. ws-dpcm-6bit (6 bits/sample packed into bytes -> sample count % 4 != 3)
    {
        let name = "ws-dpcm-6bit";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            match dpcm_6bit::encode(&payload) {
                Ok(enc) => {
                    let dec = dpcm_6bit::decode(&enc, MAX_STREAM_DECODED).unwrap();
                    assert_eq!(
                        dec.bytes.len(),
                        payload.len(),
                        "{name} [{label}]: length mismatch"
                    );
                    check_truncation_no_panic(name, &enc, dpcm_6bit::decode);
                    if label == "alternating-512" {
                        enc_512 = Some(enc);
                    }
                }
                Err(_) => {
                    assert_eq!(payload.len() % 4, 3, "{name} [{label}]: unexpected error");
                }
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), dpcm_6bit::decode);
        tested.push(name);
    }

    // 38. ws-wave-4bit-packed (4-bit quantized, requires even sample count)
    {
        let name = "ws-wave-4bit-packed";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            match wave_4bit_packed::encode(&payload) {
                Ok(enc) => {
                    let dec = wave_4bit_packed::decode(&enc, MAX_STREAM_DECODED).unwrap();
                    let expected: Vec<u8> = payload.iter().map(|b| b & 0xF0).collect();
                    assert_eq!(dec.bytes, expected, "{name} [{label}]");
                    check_truncation_no_panic(name, &enc, wave_4bit_packed::decode);
                    if label == "alternating-512" {
                        enc_512 = Some(enc);
                    }
                }
                Err(_) => {
                    assert!(payload.len() % 2 == 1);
                }
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), wave_4bit_packed::decode);
        tested.push(name);
    }

    // --- Group 4: Decode-only codecs with synthetic literal streams (7 codecs) ---

    // 39. ws-flag16-distance11
    {
        let name = "ws-flag16-distance11";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = encode_flag16_distance11_literal(&payload);
            assert_eq!(
                flag16_distance11::decoded_size(&enc).unwrap(),
                payload.len()
            );
            let dec = flag16_distance11::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, flag16_distance11::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), flag16_distance11::decode);
        tested.push(name);
    }

    // 40. ws-lz-command16-lsb
    {
        let name = "ws-lz-command16-lsb";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = encode_lz_command16_lsb_literal(&payload);
            let dec = lz_command16_lsb::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, lz_command16_lsb::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), lz_command16_lsb::decode);
        tested.push(name);
    }

    // 41. ws-lzs2
    {
        let name = "ws-lzs2";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = encode_lzs2_literal(&payload);
            let dec = lzs2::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, lzs2::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), lzs2::decode);
        tested.push(name);
    }

    // 42. ws-lzss-12-ext
    {
        let name = "ws-lzss-12-ext";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = encode_lzss_12_ext_literal(&payload);
            let dec = lzss_12_ext::decode(&enc, payload.len(), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| lzss_12_ext::decode(s, payload.len(), m));
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            lzss_12_ext::decode(s, 512, m)
        });
        tested.push(name);
    }

    // 43. ws-lzss-be-units
    {
        let name = "ws-lzss-be-units";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            if payload.is_empty() || !payload.len().is_multiple_of(16) {
                let _ = lzss_be_units::decode(&payload, 16, 16, MAX_DECODED);
                continue;
            }
            let enc = encode_lzss_be_units_literal(&payload);
            let dec = lzss_be_units::decode(&enc, 16, 16, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| lzss_be_units::decode(s, 16, 16, m));
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            lzss_be_units::decode(s, 16, 16, m)
        });
        tested.push(name);
    }

    // 44. ws-lzss-msb-distance12
    {
        let name = "ws-lzss-msb-distance12";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            let enc = encode_lzss_msb_distance12_literal(&payload);
            let dec = lzss_msb_distance12::decode(&enc, payload.len(), MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                lzss_msb_distance12::decode(s, payload.len(), m)
            });
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            lzss_msb_distance12::decode(s, 512, m)
        });
        tested.push(name);
    }

    // 45. ws-mask16-fill
    {
        let name = "ws-mask16-fill";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            if payload.is_empty() || !payload.len().is_multiple_of(16) || payload.len() > 255 * 16 {
                let _ = mask16_fill::decode(&payload, MAX_DECODED);
                continue;
            }
            let enc = encode_mask16_fill_literal(&payload);
            assert_eq!(mask16_fill::decoded_size(&enc).unwrap(), payload.len());
            let dec = mask16_fill::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            check_truncation_no_panic(name, &enc, mask16_fill::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        // 255 groups = 4080 B max for mask16-fill
        let prng_max = prng_bytes(255 * 16, 0x9999_AAAA_BBBB_CCCC);
        let enc_max = encode_mask16_fill_literal(&prng_max);
        assert_eq!(
            mask16_fill::decode(&enc_max, MAX_DECODED).unwrap().bytes,
            prng_max
        );
        check_truncation_no_panic(name, &enc_max, mask16_fill::decode);
        check_max_output_cap(name, &enc_512.unwrap(), mask16_fill::decode);
        tested.push(name);
    }

    // 48. ws-lz77-var8-msb (requires >= 8 bytes and whole 8-symbol flag groups)
    {
        let name = "ws-lz77-var8-msb";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            if payload.len() < 8 {
                assert!(lz77_var8_msb::encode(&payload).is_err(), "{name} [{label}]");
                continue;
            }
            if let Ok(enc) = lz77_var8_msb::encode(&payload) {
                let dec = lz77_var8_msb::decode(&enc, MAX_DECODED).unwrap();
                assert_eq!(dec.bytes, payload, "{name} [{label}]");
                assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
                check_truncation_no_panic(name, &enc, lz77_var8_msb::decode);
                if label == "alternating-512" {
                    enc_512 = Some(enc);
                }
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), lz77_var8_msb::decode);
        tested.push(name);
    }

    // 53. ws-tile-2x2-bits (requires length % 8 == 0)
    {
        let name = "ws-tile-2x2-bits";
        let mut enc_512 = None;
        for (label, payload) in adversarial_payloads() {
            if !payload.len().is_multiple_of(8) {
                assert!(tile_2x2_bits::encode(&payload).is_err(), "{name} [{label}]");
                continue;
            }
            let enc = tile_2x2_bits::encode(&payload).unwrap();
            let dec = tile_2x2_bits::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
            check_truncation_no_panic(name, &enc, tile_2x2_bits::decode);
            if label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        check_max_output_cap(name, &enc_512.unwrap(), tile_2x2_bits::decode);
        tested.push(name);
    }

    // 54 & 55. ws-map-pair24-rle & ws-map-word16-rle (fixed 256 x u16_le 10-bit tiles = 512 B)
    let mask_10bit = |raw: &[u8]| -> Vec<u8> {
        raw.chunks_exact(2)
            .flat_map(|c| (u16::from_le_bytes([c[0], c[1]]) & 0x03ff).to_le_bytes())
            .collect()
    };
    let map_cases: Vec<(&str, Vec<u8>)> = vec![
        ("solid-0", vec![0u8; 512]),
        (
            "solid-max",
            (0..256).flat_map(|_| 0x03ffu16.to_le_bytes()).collect(),
        ),
        ("alternating-512", mask_10bit(&alternating_bytes(512))),
        (
            "prng-512",
            mask_10bit(&prng_bytes(512, 0x1357_2468_9999_0001)),
        ),
    ];
    for (name, enc_fn, dec_fn) in [
        (
            "ws-map-pair24-rle",
            map_pair24_rle::encode as EncodeFn,
            map_pair24_rle::decode as DecodeFn,
        ),
        (
            "ws-map-word16-rle",
            map_word16_rle::encode as EncodeFn,
            map_word16_rle::decode as DecodeFn,
        ),
    ] {
        let mut enc_512 = None;
        for (label, payload) in &map_cases {
            let enc = enc_fn(payload).unwrap();
            let dec = dec_fn(&enc, MAX_DECODED).unwrap();
            assert_eq!(&dec.bytes, payload, "{name} [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
            check_truncation_no_panic(name, &enc, dec_fn);
            if *label == "alternating-512" {
                enc_512 = Some(enc);
            }
        }
        for bad in [&[][..], &[0x42], &[0x12, 0x34], &[0u8; 510], &[0u8; 514]] {
            assert!(
                enc_fn(bad).is_err(),
                "{name}: should reject len={}",
                bad.len()
            );
        }
        check_max_output_cap(name, &enc_512.unwrap(), dec_fn);
        tested.push(name);
    }

    // 56. ws-tilemap-word-rle (u16_le header + w*h 14-bit u16_le cells)
    {
        let name = "ws-tilemap-word-rle";
        let make_tm = |w: u16, h: u16, flags: u16, raw: &[u8]| -> Vec<u8> {
            let hdr = ((w - 1) & 0x1f) | (((h - 1) & 0x1f) << 5) | (flags & 0xfc00);
            let mut out = Vec::with_capacity(2 + raw.len());
            out.extend_from_slice(&hdr.to_le_bytes());
            for c in raw.chunks_exact(2) {
                let v = u16::from_le_bytes([c[0], c[1]]) & 0x3fff;
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        };
        let tm_cases = [
            ("1x1-zero", make_tm(1, 1, 0x0000, &[0x00, 0x00])),
            ("16x16-zeros", make_tm(16, 16, 0x4000, &vec![0u8; 512])),
            (
                "16x16-ff-masked",
                make_tm(16, 16, 0xc000, &vec![0xffu8; 512]),
            ),
            (
                "16x16-alt",
                make_tm(16, 16, 0x8000, &alternating_bytes(512)),
            ),
            (
                "32x32-prng",
                make_tm(32, 32, 0xfc00, &prng_bytes(2048, 0x4455_6677_8899_aabb)),
            ),
        ];
        let mut enc_512 = None;
        for (label, payload) in tm_cases {
            let enc = tilemap_word_rle::encode(&payload).unwrap();
            let dec = tilemap_word_rle::decode(&enc, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
            check_truncation_no_panic(name, &enc, tilemap_word_rle::decode);
            if label == "16x16-alt" {
                enc_512 = Some(enc);
            }
        }
        for bad in [&[][..], &[0x00], &[0x00, 0x00], &[0x00, 0x00, 0x00, 0x80]] {
            assert!(tilemap_word_rle::encode(bad).is_err());
        }
        check_max_output_cap(name, &enc_512.unwrap(), tilemap_word_rle::decode);
        tested.push(name);
    }

    // 57. ws-rowdict-rle (external banked 4-byte row dictionary)
    {
        let name = "ws-rowdict-rle";
        let mut dict = vec![0u8; 0x20000];
        for slot in 0..(dict.len() / 4) {
            let v = (slot as u32).wrapping_mul(0x9e37_79b1) ^ 0x1357_2468;
            dict[slot * 4..slot * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let make_from_refs = |refs: &[(u8, u16)]| -> Vec<u8> {
            let mut raw = Vec::with_capacity(refs.len() * 4);
            for &(bk, idx) in refs {
                let off = (usize::from(bk) << 16) + usize::from(idx) * 4;
                raw.extend_from_slice(&dict[off..off + 4]);
            }
            raw
        };
        let row_cases = [
            ("empty", Vec::new()),
            ("1-row", make_from_refs(&[(0, 0)])),
            ("repeats", make_from_refs(&[(0, 5); 128])),
            (
                "inc-and-bank-switch",
                make_from_refs(
                    &(0..128u16)
                        .map(|i| ((i / 64) as u8, i % 64))
                        .collect::<Vec<_>>(),
                ),
            ),
            (
                "mixed-4k",
                make_from_refs(
                    &(0..1024u16)
                        .map(|i| (((i * 7) & 1) as u8, (i * 13) & 0x3fff))
                        .collect::<Vec<_>>(),
                ),
            ),
        ];
        let mut enc_512 = None;
        for (label, payload) in row_cases {
            let enc = rowdict_rle::encode_with_dict(&payload, &dict).unwrap();
            let dec = rowdict_rle::decode_with_dict(&enc, &dict, Some(payload.len()), MAX_DECODED)
                .unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
            let dec_unsized = rowdict_rle::decode(&enc, &dict, None, MAX_DECODED).unwrap();
            assert_eq!(dec_unsized.bytes, payload, "{name} unsized [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                rowdict_rle::decode(s, &dict, Some(payload.len()), m)
            });
            if label == "inc-and-bank-switch" {
                enc_512 = Some(enc);
            }
        }
        assert!(rowdict_rle::encode(&[1, 2, 3], &dict).is_err());
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            rowdict_rle::decode(s, &dict, Some(512), m)
        });
        tested.push(name);
    }

    // 58. ws-tiledict-rle (external 32-byte tile dictionary)
    {
        let name = "ws-tiledict-rle";
        let mut dict = vec![0u8; 256 * 32];
        for t in 0..256usize {
            for b in 0..32usize {
                dict[t * 32 + b] = ((t * 29 + b * 11 + 5) & 0xff) as u8;
            }
        }
        let make_from_tiles = |indices: &[u16]| -> Vec<u8> {
            let mut raw = Vec::with_capacity(indices.len() * 32);
            for &idx in indices {
                let off = usize::from(idx) * 32;
                raw.extend_from_slice(&dict[off..off + 32]);
            }
            raw
        };
        let tile_cases = [
            ("empty", Vec::new()),
            ("1-tile", make_from_tiles(&[0])),
            ("repeats-512b", make_from_tiles(&[7; 16])),
            (
                "inc-512b",
                make_from_tiles(&(10..26u16).collect::<Vec<_>>()),
            ),
            (
                "mixed-4k",
                make_from_tiles(&(0..128u16).map(|i| (i * 17) & 0xff).collect::<Vec<_>>()),
            ),
        ];
        let mut enc_512 = None;
        for (label, payload) in tile_cases {
            let enc = tiledict_rle::encode_with_dict(&payload, &dict).unwrap();
            let dec = tiledict_rle::decode_with_dict(&enc, &dict, Some(payload.len()), MAX_DECODED)
                .unwrap();
            assert_eq!(dec.bytes, payload, "{name} [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} [{label}]");
            let dec_unsized = tiledict_rle::decode(&enc, &dict, None, MAX_DECODED).unwrap();
            assert_eq!(dec_unsized.bytes, payload, "{name} unsized [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                tiledict_rle::decode(s, &dict, Some(payload.len()), m)
            });
            if label == "inc-512b" {
                enc_512 = Some(enc);
            }
        }
        assert!(tiledict_rle::encode(&[0u8; 31], &dict).is_err());
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            tiledict_rle::decode(s, &dict, Some(512), m)
        });
        tested.push(name);
    }

    // 59. ws-unary16-lz-rle-inc
    {
        let name = "ws-unary16-lz-rle-inc";
        run_standard_codec(
            name,
            unary16_lz_rle_inc::encode,
            unary16_lz_rle_inc::decode,
            MAX_DECODED,
        );
        tested.push(name);
    }

    // 60. ws-nibble-word-rle
    {
        let name = "ws-nibble-word-rle";
        run_standard_codec(
            name,
            nibble_word_rle::encode,
            nibble_word_rle::decode,
            MAX_DECODED,
        );
        tested.push(name);
    }

    // 61. ws-huffman-lsb-table256 (external 256 x 3B flat code table)
    {
        let name = "ws-huffman-lsb-table256";
        let mut dict = Vec::with_capacity(huffman_lsb_table256::TABLE_BYTES);
        for sym in 0..256u16 {
            dict.extend_from_slice(&sym.to_le_bytes());
            dict.push(8);
        }
        let mut long_sample = vec![0x10u8; 511];
        long_sample.push(0xff);
        let samples: Vec<(&str, Vec<u8>)> = vec![
            ("term-only", vec![0xff]),
            ("short", vec![0x01, 0x02, 0x03, 0xff]),
            ("escaped-ff", vec![0xd0, 0xff, 0xef, 0xff, 0xf6, 0xff, 0xff]),
            ("512b", long_sample),
        ];
        let mut enc_512 = None;
        for (label, payload) in samples {
            let enc = huffman_lsb_table256::encode_with_dict(&payload, &dict).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb]);
            let dec = huffman_lsb_table256::decode_with_dict(&padded, &dict, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} round-trip [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} consumed [{label}]");
            check_truncation_no_panic(name, &enc, |s, m| {
                huffman_lsb_table256::decode_with_dict(s, &dict, m)
            });
            if label == "512b" {
                enc_512 = Some(enc);
            }
        }
        assert!(huffman_lsb_table256::encode_with_dict(&[], &dict).is_err());
        assert!(huffman_lsb_table256::encode_with_dict(&[0x01, 0x02], &dict).is_err());
        check_max_output_cap(name, &enc_512.unwrap(), |s, m| {
            huffman_lsb_table256::decode_with_dict(s, &dict, m)
        });
        tested.push(name);
    }

    // 62. ws-map-row-rle (row-deduplicated PackBits-RLE 2D tilemap)
    {
        let name = "ws-map-row-rle";
        let make_grid = |w: u16, h: u16, fill: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(4 + usize::from(w) * usize::from(h));
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.extend_from_slice(fill);
            out
        };
        let samples: Vec<(&str, Vec<u8>)> = vec![
            ("1x1", make_grid(1, 1, &[0x42])),
            ("zeros-32x16", make_grid(32, 16, &vec![0x00; 512])),
            ("ff-32x16", make_grid(32, 16, &vec![0xff; 512])),
            ("alt-32x16", make_grid(32, 16, &alternating_bytes(512))),
            (
                "prng-64x16",
                make_grid(64, 16, &prng_bytes(1024, 0x1234_5678_9abc_def0)),
            ),
        ];
        let mut enc_512 = None;
        for (label, payload) in samples {
            let enc = map_row_rle::encode(&payload).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb]);
            let dec = map_row_rle::decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} round-trip [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} consumed [{label}]");
            check_truncation_no_panic(name, &enc, map_row_rle::decode);
            if label == "alt-32x16" {
                enc_512 = Some(enc);
            }
        }
        assert!(map_row_rle::encode(&[]).is_err());
        assert!(map_row_rle::encode(&[0, 0, 1, 0]).is_err());
        check_max_output_cap(name, &enc_512.unwrap(), map_row_rle::decode);
        tested.push(name);
    }

    // 63. ws-rle-bit7-ff
    {
        let name = "ws-rle-bit7-ff";
        run_standard_codec(name, rle_bit7_ff::encode, rle_bit7_ff::decode, MAX_DECODED);
        tested.push(name);
    }

    // 64. ws-lzss-token-be-msb11
    {
        let name = "ws-lzss-token-be-msb11";
        run_standard_codec(
            name,
            lzss_token_be_msb11::encode,
            lzss_token_be_msb11::decode,
            MAX_DECODED,
        );
        tested.push(name);
    }

    // 65. ws-planar-rle-len16 (even-length 2bpp planar RLE with u16_le padded length)
    {
        let name = "ws-planar-rle-len16";
        let samples: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("2b", vec![0xaa, 0x55]),
            ("zeros-512", vec![0x00; 512]),
            ("ff-512", vec![0xff; 512]),
            ("alt-512", alternating_bytes(512)),
            ("prng-4k", prng_bytes(4096, 0x5152_5354_5556_5758)),
        ];
        let mut enc_512 = None;
        for (label, payload) in samples {
            let enc = planar_rle_len16::encode(&payload).unwrap();
            let mut padded = enc.clone();
            padded.extend_from_slice(&[0xaa, 0xbb]);
            let dec = planar_rle_len16::decode(&padded, MAX_DECODED).unwrap();
            assert_eq!(dec.bytes, payload, "{name} round-trip [{label}]");
            assert_eq!(dec.consumed, enc.len(), "{name} consumed [{label}]");
            check_truncation_no_panic(name, &enc, planar_rle_len16::decode);
            if label == "alt-512" {
                enc_512 = Some(enc);
            }
        }
        assert!(planar_rle_len16::encode(&[0x01]).is_err());
        check_max_output_cap(name, &enc_512.unwrap(), planar_rle_len16::decode);
        tested.push(name);
    }

    // Verify 1-to-1 coverage with ws_compress::catalog::FORMATS (65/65).
    let mut catalog_ids: Vec<&str> = catalog::FORMATS.iter().map(|f| f.id.as_str()).collect();
    catalog_ids.sort_unstable();
    let mut tested_sorted: Vec<&str> = tested.clone();
    tested_sorted.sort_unstable();
    tested_sorted.dedup();
    assert_eq!(
        tested_sorted, catalog_ids,
        "tested codec set must exactly match catalog::FORMATS (65/65)"
    );
    assert_eq!(tested_sorted.len(), 65);
}

#[test]
fn adversarial_malformed_streams_never_panic_or_violate_bounds_across_all_65_codecs() {
    let tree = build_huffman_16_tree();
    let row_dict = prng_bytes(0x20000, 0x1122_3344_5566_7788);
    let tile_dict = prng_bytes(256 * 32, 0x8877_6655_4433_2211);
    let mut huff256_dict = Vec::with_capacity(huffman_lsb_table256::TABLE_BYTES);
    for sym in 0..256u16 {
        huff256_dict.extend_from_slice(&sym.to_le_bytes());
        huff256_dict.push(8);
    }
    let lengths = [0usize, 1, 2, 3, 4, 7, 8, 15, 16, 17, 32, 64, 256];
    let mut corpora: Vec<Vec<u8>> = Vec::new();
    for &len in &lengths {
        corpora.push(vec![0x00; len]);
        corpora.push(vec![0xFF; len]);
        corpora.push(alternating_bytes(len));
        corpora.push(prng_bytes(
            len,
            0xDEAD_BEEF_0000_0001u64.wrapping_add(len as u64),
        ));
    }

    let check = |name: &str, src: &[u8], limit: usize, res: Result<DecodeOutcome>| {
        if let Ok(out) = res {
            assert!(
                out.bytes.len() <= limit,
                "{name}: decoded {} bytes exceeding max_output={limit} on len={}",
                out.bytes.len(),
                src.len()
            );
            assert!(
                out.consumed <= src.len(),
                "{name}: consumed {} bytes exceeding src.len()={}",
                out.consumed,
                src.len()
            );
        }
    };

    for src in &corpora {
        for &limit in &[0usize, 8, 512] {
            check(
                "ws-byte-lzss-ring8",
                src,
                limit,
                byte_lzss_ring8::decode(src, limit),
            );
            check(
                "ws-counted-word-lz",
                src,
                limit,
                counted_word_lz::decode(src, limit),
            );
            check("ws-dict16-rle", src, limit, dict16_rle::decode(src, limit));
            check(
                "ws-dpcm-4bit-nibble",
                src,
                limit,
                dpcm_4bit_nibble::decode(src, limit),
            );
            check(
                "ws-dpcm-4bit-sm",
                src,
                limit,
                dpcm_4bit_sm::decode(src, limit),
            );
            check("ws-dpcm-6bit", src, limit, dpcm_6bit::decode(src, limit));
            check(
                "ws-flag16-distance11",
                src,
                limit,
                flag16_distance11::decode(src, limit),
            );
            check(
                "ws-huffman-static",
                src,
                limit,
                huffman_static::decode(src, &tree, None, limit),
            );
            check(
                "ws-huffman-static-sized",
                src,
                limit,
                huffman_static::decode(src, &tree, Some(limit.min(32)), limit),
            );
            check("ws-lz44", src, limit, lz44::decode(src, None, limit));
            check("ws-lz-bits-16", src, limit, lz_bits_16::decode(src, limit));
            check(
                "ws-lz-command16-lsb",
                src,
                limit,
                lz_command16_lsb::decode(src, limit),
            );
            check("ws-lz-rle-7f", src, limit, lz_rle_7f::decode(src, limit));
            check(
                "ws-lz-rle-pat",
                src,
                limit,
                lz_rle_pat::decode(src, limit.min(32), limit),
            );
            check("ws-lz-tile-7b", src, limit, lz_tile_7b::decode(src, limit));
            check("ws-lz-u8-zero", src, limit, lz_u8_zero::decode(src, limit));
            check(
                "ws-lz-word16-msb",
                src,
                limit,
                lz_word16_msb::decode(src, limit),
            );
            check(
                "ws-lz-word-counted",
                src,
                limit,
                lz_word_counted::decode(src, limit),
            );
            check("ws-lzs2", src, limit, lzs2::decode(src, limit));
            check("ws-lzss-11-5", src, limit, lzss_11_5::decode(src, limit));
            check(
                "ws-lzss-11-5-direct",
                src,
                limit,
                lzss_11_5_direct::decode(src, limit),
            );
            check(
                "ws-lzss-12",
                src,
                limit,
                lzss_12::decode(src, limit.min(32), limit),
            );
            check(
                "ws-lzss-12-4-msb",
                src,
                limit,
                lzss_12_4_msb::decode(src, limit),
            );
            check(
                "ws-lzss-12-ext",
                src,
                limit,
                lzss_12_ext::decode(src, limit.min(32), limit),
            );
            check(
                "ws-lzss-bandai-g",
                src,
                limit,
                lzss_bandai_g::decode(src, limit),
            );
            check(
                "ws-lzss-bandai-g-2p",
                src,
                limit,
                lzss_bandai_g::decode_2plane(src, 0, limit),
            );
            check(
                "ws-lzss-be-units",
                src,
                limit,
                lzss_be_units::decode(src, 16, 16, limit),
            );
            check(
                "ws-lzss-msb-distance12",
                src,
                limit,
                lzss_msb_distance12::decode(src, limit.min(32), limit),
            );
            check(
                "ws-lzss-token-be",
                src,
                limit,
                lzss_token_be::decode(src, limit),
            );
            check(
                "ws-lzss-u16-zero",
                src,
                limit,
                lzss_u16_zero::decode(src, limit),
            );
            check(
                "ws-mask16-fill",
                src,
                limit,
                mask16_fill::decode(src, limit),
            );
            check(
                "ws-nibble-lzss-ring8",
                src,
                limit,
                nibble_lzss_ring8::decode(src, limit),
            );
            check(
                "ws-okumura-lzss",
                src,
                limit,
                okumura::decode(src, limit.min(32), BitOrder::LsbFirst, 0, limit),
            );
            check("ws-planar-rle", src, limit, planar_rle::decode(src, limit));
            check(
                "ws-rle16-bit15",
                src,
                limit,
                rle16_bit15::decode(src, limit),
            );
            check(
                "ws-rle2-double-byte",
                src,
                limit,
                rle2_double_byte::decode(src, 1, limit),
            );
            check("ws-rle-77ee", src, limit, rle_77ee::decode(src, limit));
            check(
                "ws-rle-lz4-cmd",
                src,
                limit,
                rle_lz4_cmd::decode(src, limit),
            );
            check("ws-rle-pcm-00", src, limit, rle_pcm_00::decode(src, limit));
            check(
                "ws-rle-word-7b",
                src,
                limit,
                rle_word_7b::decode(src, limit),
            );
            check(
                "ws-strided-rle",
                src,
                limit,
                strided_rle::decode(src, 4, limit),
            );
            check(
                "ws-tile-xor-pack",
                src,
                limit,
                tile_xor_pack::decode(src, limit),
            );
            check(
                "ws-tilemap-2bit",
                src,
                limit,
                tilemap_2bit::decode(src, limit),
            );
            check(
                "ws-wave-4bit-packed",
                src,
                limit,
                wave_4bit_packed::decode(src, limit),
            );
            check(
                "ws-word-rle-00",
                src,
                limit,
                word_rle_00::decode(src, None, limit),
            );
            check(
                "ws-word-rle-flag",
                src,
                limit,
                word_rle_flag::decode(src, limit),
            );
            check("ws-zero-rle16", src, limit, zero_rle16::decode(src, limit));
            check(
                "ws-lzss-u8-neg12-zero",
                src,
                limit,
                lzss_u8_neg12_zero::decode(src, limit),
            );
            check(
                "ws-lz77-var8-msb",
                src,
                limit,
                lz77_var8_msb::decode(src, limit),
            );
            check(
                "ws-lz-bit8-msb",
                src,
                limit,
                lz_bit8_msb::decode(src, limit),
            );
            check(
                "ws-lz16-cmd-neg16",
                src,
                limit,
                lz16_cmd_neg16::decode(src, limit),
            );
            check(
                "ws-lzss-ring16",
                src,
                limit,
                lzss_ring16::decode(src, None, limit),
            );
            check(
                "ws-lzss-ring16-sized",
                src,
                limit,
                lzss_ring16::decode(src, Some(limit.min(32)), limit),
            );
            check(
                "ws-lz-cmd8-d12-zero",
                src,
                limit,
                lz_cmd8_d12_zero::decode(src, limit),
            );
            check(
                "ws-nibble-eg1-rle",
                src,
                limit,
                nibble_eg1_rle::decode(src, limit),
            );
            check(
                "ws-tile-2x2-bits",
                src,
                limit,
                tile_2x2_bits::decode(src, limit),
            );
            check(
                "ws-map-pair24-rle",
                src,
                limit,
                map_pair24_rle::decode(src, limit),
            );
            check(
                "ws-map-word16-rle",
                src,
                limit,
                map_word16_rle::decode(src, limit),
            );
            check(
                "ws-tilemap-word-rle",
                src,
                limit,
                tilemap_word_rle::decode(src, limit),
            );
            check(
                "ws-rowdict-rle",
                src,
                limit,
                rowdict_rle::decode(src, &row_dict, None, limit),
            );
            check(
                "ws-rowdict-rle-sized",
                src,
                limit,
                rowdict_rle::decode(src, &row_dict, Some((limit.min(32) / 4) * 4), limit),
            );
            check(
                "ws-tiledict-rle",
                src,
                limit,
                tiledict_rle::decode(src, &tile_dict, None, limit),
            );
            check(
                "ws-tiledict-rle-sized",
                src,
                limit,
                tiledict_rle::decode(src, &tile_dict, Some((limit.min(64) / 32) * 32), limit),
            );
            check(
                "ws-unary16-lz-rle-inc",
                src,
                limit,
                unary16_lz_rle_inc::decode(src, limit),
            );
            check(
                "ws-nibble-word-rle",
                src,
                limit,
                nibble_word_rle::decode(src, limit),
            );
            check(
                "ws-huffman-lsb-table256",
                src,
                limit,
                huffman_lsb_table256::decode(src, &huff256_dict, limit),
            );
            check(
                "ws-map-row-rle",
                src,
                limit,
                map_row_rle::decode(src, limit),
            );
            check(
                "ws-rle-bit7-ff",
                src,
                limit,
                rle_bit7_ff::decode(src, limit),
            );
            check(
                "ws-lzss-token-be-msb11",
                src,
                limit,
                lzss_token_be_msb11::decode(src, limit),
            );
            check(
                "ws-planar-rle-len16",
                src,
                limit,
                planar_rle_len16::decode(src, limit),
            );
        }
    }
}
