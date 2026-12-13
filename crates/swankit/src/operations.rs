//! Typed product dispatch. Metadata is composed explicitly; owner APIs parse bytes.
use crate::{compress, extract, gfx, patch, text, Toolkit};
use formatkit_catalog::FormatId;
use formatkit_core::{Error, Image, Result};
use serde_json::Value;
impl Toolkit {
    fn available(&self, id: FormatId) -> Result<()> {
        self.catalog()
            .module(id)
            .map(|_| ())
            .ok_or_else(|| Error::Unsupported(format!("format module is unavailable: {id}")))
    }
    pub fn tiles(
        &self,
        bytes: &[u8],
        format: gfx::TileFormat,
        palette: &[[u8; 4]],
        layout: gfx::AtlasLayout,
    ) -> Result<Image> {
        self.available(format.id())?;
        gfx::render_atlas(bytes, format, palette, layout)
    }
    pub fn snapshot(
        &self,
        bytes: &[u8],
        color: bool,
        profile: gfx::RenderProfile,
    ) -> Result<Image> {
        self.available(gfx::catalog::SCREEN_MAP)?;
        extract::snapshot(bytes, color, profile)
    }
    /// Compose per-scanline display ports over one captured RAM image.
    /// Changes to palette RAM or tiles within the frame require more evidence.
    pub fn snapshot_with_line_ports(
        &self,
        bytes: &[u8],
        color: bool,
        profile: gfx::RenderProfile,
        rows: &[[u8; 256]],
    ) -> Result<Image> {
        self.available(gfx::catalog::SCREEN_MAP)?;
        extract::snapshot_with_line_ports(bytes, color, profile, Some(rows))
    }
    pub fn extract_text(
        &self,
        bytes: &[u8],
        definition: &text::TextDefinition,
        table: &str,
    ) -> Result<Value> {
        self.available(text::catalog::TEXT_TABLE)?;
        extract::text_table(bytes, definition, table)
    }
    pub fn extract_font(
        &self,
        bytes: &[u8],
        definition: &text::TextDefinition,
        font: &str,
        columns: u32,
    ) -> Result<Image> {
        self.available(text::catalog::FONT_STRIP)?;
        extract::font_atlas(bytes, definition, font, columns)
    }
    pub fn extract_codec(
        &self,
        bytes: &[u8],
        definition: &extract::CodecDefinition,
    ) -> Result<compress::DecodeOutcome> {
        self.available(match definition.codec {
            extract::Codec::LzssBeUnits(_) => compress::catalog::LZSS_BE_UNITS_ID,
            extract::Codec::LzRle7f => compress::catalog::LZ_RLE_7F_ID,
            extract::Codec::LzBits16 => compress::catalog::LZ_BITS_16_ID,
            extract::Codec::LzU8Zero => compress::catalog::LZ_U8_ZERO_ID,
            extract::Codec::LzWord16Msb => compress::catalog::LZ_WORD16_MSB_ID,
            extract::Codec::LzWordCounted => compress::catalog::LZ_WORD_COUNTED_ID,
            extract::Codec::OkumuraLzss => compress::catalog::OKUMURA_ID,
            extract::Codec::LzssU16Zero => compress::catalog::LZSS_U16_ZERO_ID,
            extract::Codec::Lzss12 => compress::catalog::LZSS_12_ID,
            extract::Codec::Lzss12Ext => compress::catalog::LZSS_12_EXT_ID,
            extract::Codec::Flag16Distance11 => compress::catalog::FLAG16_DISTANCE11_ID,
            extract::Codec::Mask16Fill => compress::catalog::MASK16_FILL_ID,
            extract::Codec::LzCommand16Lsb => compress::catalog::LZ_COMMAND16_LSB_ID,
            extract::Codec::LzssMsbDistance12 => compress::catalog::LZSS_MSB_DISTANCE12_ID,
            extract::Codec::Rle77ee => compress::catalog::RLE_77EE_ID,
            extract::Codec::RlePcm00 => compress::catalog::RLE_PCM_00_ID,
            extract::Codec::CountedWordLz => compress::catalog::COUNTED_WORD_LZ_ID,
            extract::Codec::Dpcm6bit => compress::catalog::DPCM_6BIT_ID,
            extract::Codec::Lzss11_5 => compress::catalog::LZSS_11_5_ID,
            extract::Codec::PlanarRle => compress::catalog::PLANAR_RLE_ID,
            extract::Codec::LzssTokenBe => compress::catalog::LZSS_TOKEN_BE_ID,
            extract::Codec::NibbleLzssRing8 => compress::catalog::NIBBLE_LZSS_RING8_ID,
            extract::Codec::ByteLzssRing8 => compress::catalog::BYTE_LZSS_RING8_ID,
            extract::Codec::ZeroRle16 => compress::catalog::ZERO_RLE16_ID,
            extract::Codec::LzTile7b => compress::catalog::LZ_TILE_7B_ID,
            extract::Codec::Dpcm4bitNibble => compress::catalog::DPCM_4BIT_NIBBLE_ID,
            extract::Codec::LzRlePat => compress::catalog::LZ_RLE_PAT_ID,
            extract::Codec::LzssBandaiG => compress::catalog::LZSS_BANDAI_G_ID,
            extract::Codec::Rle16Bit15 => compress::catalog::RLE16_BIT15_ID,
            extract::Codec::TileXorPack => compress::catalog::TILE_XOR_PACK_ID,
            extract::Codec::Lzss11_5Direct => compress::catalog::LZSS_11_5_DIRECT_ID,
            extract::Codec::HuffmanStatic => compress::catalog::HUFFMAN_STATIC_ID,
            extract::Codec::RleLz4Cmd => compress::catalog::RLE_LZ4_CMD_ID,
            extract::Codec::WordRle00 => compress::catalog::WORD_RLE_00_ID,
            extract::Codec::Dpcm4bitSm => compress::catalog::DPCM_4BIT_SM_ID,
            extract::Codec::Wave4bitPacked => compress::catalog::WAVE_4BIT_PACKED_ID,
            extract::Codec::Tilemap2bit => compress::catalog::TILEMAP_2BIT_ID,
            extract::Codec::Lzss12_4Msb => compress::catalog::LZSS_12_4_MSB_ID,
            extract::Codec::StridedRle => compress::catalog::STRIDED_RLE_ID,
            extract::Codec::Dict16Rle => compress::catalog::DICT16_RLE_ID,
            extract::Codec::Lz44 => compress::catalog::LZ44_ID,
            extract::Codec::Rle2DoubleByte => compress::catalog::RLE2_DOUBLE_BYTE_ID,
            extract::Codec::RleWord7b => compress::catalog::RLE_WORD_7B_ID,
            extract::Codec::WordRleFlag => compress::catalog::WORD_RLE_FLAG_ID,
            extract::Codec::Lzs2 => compress::catalog::LZS2_ID,
            extract::Codec::LzssU8Neg12Zero => compress::catalog::LZSS_U8_NEG12_ZERO_ID,
            extract::Codec::Lz77Var8Msb => compress::catalog::LZ77_VAR8_MSB_ID,
            extract::Codec::LzBit8Msb => compress::catalog::LZ_BIT8_MSB_ID,
            extract::Codec::Lz16CmdNeg16 => compress::catalog::LZ16_CMD_NEG16_ID,
            extract::Codec::LzssRing16 => compress::catalog::LZSS_RING16_ID,
            extract::Codec::LzCmd8D12Zero => compress::catalog::LZ_CMD8_D12_ZERO_ID,
            extract::Codec::NibbleEg1Rle => compress::catalog::NIBBLE_EG1_RLE_ID,
            extract::Codec::Tile2x2Bits => compress::catalog::TILE_2X2_BITS_ID,
            extract::Codec::MapPair24Rle => compress::catalog::MAP_PAIR24_RLE_ID,
            extract::Codec::MapWord16Rle => compress::catalog::MAP_WORD16_RLE_ID,
            extract::Codec::TilemapWordRle => compress::catalog::TILEMAP_WORD_RLE_ID,
            extract::Codec::RowdictRle => compress::catalog::ROWDICT_RLE_ID,
            extract::Codec::TiledictRle => compress::catalog::TILEDICT_RLE_ID,
            extract::Codec::Unary16LzRleInc => compress::catalog::UNARY16_LZ_RLE_INC_ID,
            extract::Codec::NibbleWordRle => compress::catalog::NIBBLE_WORD_RLE_ID,
            extract::Codec::HuffmanLsbTable256 => compress::catalog::HUFFMAN_LSB_TABLE256_ID,
            extract::Codec::MapRowRle => compress::catalog::MAP_ROW_RLE_ID,
            extract::Codec::RleBit7Ff => compress::catalog::RLE_BIT7_FF_ID,
            extract::Codec::LzssTokenBeMsb11 => compress::catalog::LZSS_TOKEN_BE_MSB11_ID,
            extract::Codec::PlanarRleLen16 => compress::catalog::PLANAR_RLE_LEN16_ID,
        })?;
        definition.decode(bytes)
    }
    pub fn extract_codec_with_provenance(
        &self,
        bytes: &[u8],
        definition: &extract::CodecDefinition,
    ) -> Result<(compress::DecodeOutcome, Option<Value>)> {
        let decoded = self.extract_codec(bytes, definition)?;
        let provenance = definition.provenance(bytes, &decoded)?;
        Ok((decoded, provenance))
    }
    pub fn extract_sound(
        &self,
        bytes: &[u8],
        definition: &extract::SoundDefinition,
    ) -> Result<Value> {
        self.available(match definition.format {
            extract::SoundFormat::UnsignedPcm => crate::sound::catalog::UNSIGNED_PCM,
            extract::SoundFormat::SignedPcm => crate::sound::catalog::SIGNED_PCM,
            extract::SoundFormat::Wave => crate::sound::catalog::WAVE,
            extract::SoundFormat::SdkSequence => crate::sound::catalog::SDK_SEQUENCE,
            extract::SoundFormat::CellSequence => crate::sound::catalog::CELL_SEQUENCE,
            extract::SoundFormat::ByteSequence => crate::sound::catalog::BYTE_SEQUENCE,
        })?;
        definition.extract(bytes)
    }
    pub fn apply_patch(
        &self,
        bytes: &[u8],
        base: &[u8],
        options: patch::ApplyOptions,
    ) -> Result<Vec<u8>> {
        self.apply_patch_with_limit(bytes, base, options, patch::DEFAULT_MAX_OUTPUT_SIZE)
    }
    pub fn apply_patch_with_limit(
        &self,
        bytes: &[u8],
        base: &[u8],
        options: patch::ApplyOptions,
        max_output: usize,
    ) -> Result<Vec<u8>> {
        match patch::PatchFormat::detect(bytes) {
            Some(patch::PatchFormat::Bps) => {
                self.apply_bps_patch_with_limit(bytes, base, max_output)
            }
            Some(patch::PatchFormat::Ups) => {
                Err(Error::Unsupported("UPS patches are not supported".into()))
            }
            Some(patch::PatchFormat::Ips) | None => {
                self.apply_ips_patch_with_limit(bytes, base, options, max_output)
            }
        }
    }
    pub fn apply_ips_patch_with_limit(
        &self,
        bytes: &[u8],
        base: &[u8],
        options: patch::ApplyOptions,
        max_output: usize,
    ) -> Result<Vec<u8>> {
        self.available(patch::catalog::IPS_ID)?;
        patch::Patch::parse(bytes)?.apply(base, options, max_output)
    }
    pub fn apply_bps_patch(&self, bytes: &[u8], base: &[u8]) -> Result<Vec<u8>> {
        self.apply_bps_patch_with_limit(bytes, base, patch::DEFAULT_MAX_OUTPUT_SIZE)
    }
    pub fn apply_bps_patch_with_limit(
        &self,
        bytes: &[u8],
        base: &[u8],
        max_output: usize,
    ) -> Result<Vec<u8>> {
        self.available(patch::catalog::BPS_ID)?;
        patch::bps::BpsPatch::parse(bytes)?.apply(base, max_output)
    }
    pub fn create_patch(&self, base: &[u8], target: &[u8]) -> Result<Vec<u8>> {
        self.available(patch::catalog::IPS_ID)?;
        patch::create(base, target)
    }
    pub fn create_bps_patch(&self, base: &[u8], target: &[u8]) -> Result<Vec<u8>> {
        self.available(patch::catalog::BPS_ID)?;
        Ok(patch::bps::BpsPatch::create(base, target, None))
    }
}
