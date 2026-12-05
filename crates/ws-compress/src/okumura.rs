//! Raw Okumura streams with an externally supplied decoded size.
//! The underlying ring decoder and tree encoder belong to Formatkit.
use crate::{BitOrder, DecodeOutcome};
use formatkit_codec::{okumura_lzss_compress, okumura_lzss_consumed_with_limit};
use formatkit_core::Result;

/// Decode exactly `decoded_size` bytes; reject a token crossing that boundary.
pub fn decode(
    src: &[u8],
    decoded_size: usize,
    order: BitOrder,
    fill: u8,
    max_output: usize,
) -> Result<DecodeOutcome> {
    okumura_lzss_consumed_with_limit(src, decoded_size, order, fill, max_output)
}

/// Encode with the same bit order and initial ring fill as the decoder.
pub fn encode(src: &[u8], order: BitOrder, fill: u8) -> Vec<u8> {
    okumura_lzss_compress(src, order, fill)
}
