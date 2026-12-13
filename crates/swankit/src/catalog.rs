//! Explicit composition. Ownership and probes stay in each format crate.
use formatkit_catalog::{catalog::EmbeddedFormatSupport, FormatDescriptor, FormatId};
use formatkit_runtime::{FormatModule, ModuleCatalog, ModuleCatalogError, ModuleState};

const fn str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn find_embedded(
    table: &'static [EmbeddedFormatSupport],
    id: FormatId,
) -> &'static EmbeddedFormatSupport {
    let mut i = 0;
    while i < table.len() {
        if str_eq(table[i].id.as_str(), id.as_str()) {
            return &table[i];
        }
        i += 1;
    }
    panic!("unknown FormatId in embedded support table")
}

const fn row(
    id: FormatId,
    owner: &'static str,
    descriptor: Option<&'static FormatDescriptor>,
    embedded: Option<&'static EmbeddedFormatSupport>,
) -> FormatModule {
    FormatModule {
        format: id,
        owner,
        #[allow(deprecated)]
        state: ModuleState::Legacy,
        descriptor,
        embedded_support: embedded,
        writer_contract: None,
        namespace_semantics: None,
        operations: &[],
    }
}

const fn compress_row(id: FormatId) -> FormatModule {
    row(
        id,
        "ws-compress",
        None,
        Some(ws_compress::catalog::support_for(id)),
    )
}

const fn embedded_row(
    id: FormatId,
    owner: &'static str,
    table: &'static [EmbeddedFormatSupport],
) -> FormatModule {
    row(id, owner, None, Some(find_embedded(table, id)))
}

/// Runtime rows carry owner metadata. Typed APIs dispatch Rust values directly;
/// these rows do not claim strict runtime callbacks or writer proof contracts.
pub static MODULES: &[FormatModule] = &[
    #[cfg(feature = "saves")]
    row(
        crate::save_image::catalog::SAVE_IMAGE,
        "ws-save",
        Some(&crate::save_image::catalog::SAVE_FORMAT),
        None,
    ),
    #[cfg(feature = "saves")]
    row(
        crate::saves::catalog::DEFINED_SAVE,
        "ws-saves",
        None,
        Some(&crate::saves::catalog::SAVE_SUPPORT),
    ),
    row(
        ws_rom::catalog::ROM_ID,
        "ws-rom",
        Some(&ws_rom::catalog::ROM_FORMAT),
        None,
    ),
    row(
        ws_patch::catalog::IPS_ID,
        "ws-patch",
        Some(&ws_patch::catalog::IPS_FORMAT),
        None,
    ),
    row(
        ws_patch::catalog::BPS_ID,
        "ws-patch",
        Some(&ws_patch::catalog::BPS_FORMAT),
        None,
    ),
    compress_row(ws_compress::catalog::LZ_RLE_7F_ID),
    compress_row(ws_compress::catalog::LZ_BITS_16_ID),
    compress_row(ws_compress::catalog::LZSS_12_ID),
    compress_row(ws_compress::catalog::LZSS_U16_ZERO_ID),
    compress_row(ws_compress::catalog::OKUMURA_ID),
    compress_row(ws_compress::catalog::LZ_U8_ZERO_ID),
    compress_row(ws_compress::catalog::LZ_WORD16_MSB_ID),
    compress_row(ws_compress::catalog::LZ_WORD_COUNTED_ID),
    embedded_row(
        ws_gfx::catalog::TILE_2BPP,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::TILE_4BPP_PLANAR,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::TILE_4BPP_PACKED,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::MONO_PALETTES,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::COLOR_PALETTES,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::SCREEN_MAP,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_gfx::catalog::SPRITE_TABLE,
        "ws-gfx",
        ws_gfx::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_text::catalog::CHARACTER_MAP,
        "ws-text",
        ws_text::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_text::catalog::TEXT_TABLE,
        "ws-text",
        ws_text::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_text::catalog::FONT_STRIP,
        "ws-text",
        ws_text::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_sound::catalog::WAVE,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_sound::catalog::BYTE_SEQUENCE,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_sound::catalog::CELL_SEQUENCE,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_sound::catalog::SDK_SEQUENCE,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    embedded_row(
        ws_sound::catalog::UNSIGNED_PCM,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    compress_row(ws_compress::catalog::LZSS_12_EXT_ID),
    compress_row(ws_compress::catalog::FLAG16_DISTANCE11_ID),
    compress_row(ws_compress::catalog::MASK16_FILL_ID),
    compress_row(ws_compress::catalog::LZ_COMMAND16_LSB_ID),
    compress_row(ws_compress::catalog::LZSS_MSB_DISTANCE12_ID),
    compress_row(ws_compress::catalog::LZSS_BE_UNITS_ID),
    embedded_row(
        ws_sound::catalog::SIGNED_PCM,
        "ws-sound",
        ws_sound::catalog::EMBEDDED,
    ),
    compress_row(ws_compress::catalog::RLE_77EE_ID),
    compress_row(ws_compress::catalog::RLE_PCM_00_ID),
    compress_row(ws_compress::catalog::COUNTED_WORD_LZ_ID),
    compress_row(ws_compress::catalog::DPCM_6BIT_ID),
    compress_row(ws_compress::catalog::LZSS_11_5_ID),
    compress_row(ws_compress::catalog::PLANAR_RLE_ID),
    compress_row(ws_compress::catalog::LZSS_TOKEN_BE_ID),
    compress_row(ws_compress::catalog::NIBBLE_LZSS_RING8_ID),
    compress_row(ws_compress::catalog::BYTE_LZSS_RING8_ID),
    compress_row(ws_compress::catalog::ZERO_RLE16_ID),
    compress_row(ws_compress::catalog::LZ_TILE_7B_ID),
    compress_row(ws_compress::catalog::DPCM_4BIT_NIBBLE_ID),
    compress_row(ws_compress::catalog::LZ_RLE_PAT_ID),
    compress_row(ws_compress::catalog::LZSS_BANDAI_G_ID),
    compress_row(ws_compress::catalog::RLE16_BIT15_ID),
    compress_row(ws_compress::catalog::TILE_XOR_PACK_ID),
    compress_row(ws_compress::catalog::LZSS_11_5_DIRECT_ID),
    compress_row(ws_compress::catalog::HUFFMAN_STATIC_ID),
    compress_row(ws_compress::catalog::RLE_LZ4_CMD_ID),
    compress_row(ws_compress::catalog::WORD_RLE_00_ID),
    compress_row(ws_compress::catalog::DPCM_4BIT_SM_ID),
    compress_row(ws_compress::catalog::WAVE_4BIT_PACKED_ID),
    compress_row(ws_compress::catalog::TILEMAP_2BIT_ID),
    compress_row(ws_compress::catalog::LZSS_12_4_MSB_ID),
    compress_row(ws_compress::catalog::STRIDED_RLE_ID),
    compress_row(ws_compress::catalog::DICT16_RLE_ID),
    compress_row(ws_compress::catalog::LZ44_ID),
    compress_row(ws_compress::catalog::RLE2_DOUBLE_BYTE_ID),
    compress_row(ws_compress::catalog::RLE_WORD_7B_ID),
    compress_row(ws_compress::catalog::WORD_RLE_FLAG_ID),
    compress_row(ws_compress::catalog::LZS2_ID),
    compress_row(ws_compress::catalog::LZSS_U8_NEG12_ZERO_ID),
    compress_row(ws_compress::catalog::LZ77_VAR8_MSB_ID),
    compress_row(ws_compress::catalog::LZ_BIT8_MSB_ID),
    compress_row(ws_compress::catalog::LZ16_CMD_NEG16_ID),
    compress_row(ws_compress::catalog::LZSS_RING16_ID),
    compress_row(ws_compress::catalog::LZ_CMD8_D12_ZERO_ID),
    compress_row(ws_compress::catalog::NIBBLE_EG1_RLE_ID),
    compress_row(ws_compress::catalog::TILE_2X2_BITS_ID),
    compress_row(ws_compress::catalog::MAP_PAIR24_RLE_ID),
    compress_row(ws_compress::catalog::MAP_WORD16_RLE_ID),
    compress_row(ws_compress::catalog::TILEMAP_WORD_RLE_ID),
    compress_row(ws_compress::catalog::ROWDICT_RLE_ID),
    compress_row(ws_compress::catalog::TILEDICT_RLE_ID),
    compress_row(ws_compress::catalog::UNARY16_LZ_RLE_INC_ID),
    compress_row(ws_compress::catalog::NIBBLE_WORD_RLE_ID),
    compress_row(ws_compress::catalog::HUFFMAN_LSB_TABLE256_ID),
    compress_row(ws_compress::catalog::MAP_ROW_RLE_ID),
    compress_row(ws_compress::catalog::RLE_BIT7_FF_ID),
    compress_row(ws_compress::catalog::LZSS_TOKEN_BE_MSB11_ID),
    compress_row(ws_compress::catalog::PLANAR_RLE_LEN16_ID),
];

pub fn compose() -> std::result::Result<ModuleCatalog, ModuleCatalogError> {
    ModuleCatalog::new(MODULES)
}
