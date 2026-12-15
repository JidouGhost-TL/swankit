# Changelog

All notable changes to `swankit` are documented in this file.

## [0.2.9] - 2026-12-15

### Fixed

- Preserve occupied slots during save repair. Correct checksum ranges, active record selection and paired values in affected save layouts. Users of earlier versions should keep an untouched backup before repairing a save.
- Honor sample headers, trailing bytes and packed 4-bit effects in audio previews while preserving the stored data for replacement.

## [0.2.8] - 2026-12-12

### Added
- **Record-Level Multi-String Export & Replacement (`ws-assets`, `swankit-cli`)**: Added `swankit assets strings` (`swankit.strings/1` JSON) and `.strings.json` input support in `assets replace` with `in_place`, `sequential`, and `repack` modes, support for text-typed `DataTable` and `Other` entries, and custom 1–2 byte `--terminator <HEX>` delimiters.
- **First-Class BPS Patching (`ws-patch`, `swankit`, `swankit-cli`, `swankit-py`)**: Added BPS to the patch catalog and capabilities contract, auto-detected IPS/BPS in `swankit patch apply`, added `--format ips|bps` (or `.bps` extension) to `swankit patch create`, and exposed `bps_apply` / `bps_create` in `swankit-py`.
- **`formatkit 0.2.4` Upstream Adoption (`ws-assets`, `ws-saves`, `ws-text`, `ws-gfx`, `ws-patch`, `ws-compress`)**: Upgraded all `formatkit-*` dependencies to `0.2.4` and adopted `formatkit-asset-map`, `formatkit-layout::text::string_bank`, `Charmap::encode_without_terminator`, `formatkit-pixel::{atlas::rotate_rgba, tilemap::analyze_tile_usage}`, `formatkit-schema::{GuardSpec::AnyOf/NonBlank, Value::diff_json_edits}`, and `formatkit-patch::bps::BpsPatch::splice_against_base_with`.

### Fixed
- **Compressed Replace & Asset Extraction (`ws-assets`, `swankit-cli`)**: Synced compressed `stored_length` and `reserved_capacity` on shorter in-place replacements, auto-created parent directories for `--output`, preserved `Reference::bank` / `format_id` round-trips, and aligned catalog/capability reporting.

## [0.2.7] - 2026-12-11

### Added
- **Hardware PPU Layer Split (`ws-gfx`, `swankit-cli`, `swankit-wasm`)**: Added hardware PPU BG1/BG2/OBJ layer split rendering API (`render_ppu_layers`), `swankit ppu split` CLI subcommand, and WASM helper.
- **Full Codec Write Parity (`ws-compress`, `ws-assets`)**: Implemented encoders for all remaining decode-only codecs (`flag16_distance11`, `lzss_be_units`, `lzss_12_ext`, `lz_command16_lsb`, `mask16_fill`, `lzs2`, `lzss_msb_distance12`), bringing all `65` catalog codecs to `write: true`, and wired full codec + framing write parity into `ws-assets`.
- **First-Class Code Mods & Patching (`ws-patch`, `ws-assets`, `swankit-cli`, `swankit-wasm`)**: Re-exported `formatkit_patch::{bps, PatchFormat}`, added `code_mods` (raw byte hunks with optional expected-byte guards and external IPS/BPS1 patches, collision detection, `--allow-overlap`) to `BatchSpec` and `replace_batch_with_code_mods`, and exposed `apply_patch` / `apply_code_mods` in `swankit-wasm`.
- **Batch Replace, Upright Rotation, Tile-Usage Audit & Checksum CLI (`ws-assets`, `swankit-cli`)**: Added `swankit assets replace-batch`, `--upright` auto-rotation for vertical ROMs, `swankit assets tile-usage` shared/unique tile index auditing, and standalone `swankit checksum` verification/repair.

### Fixed
- **Codec Framing, Palettes & Asset Maps (`ws-assets`, `swankit-wasm`)**: Preserved codec stream header tags on replace (`ws-lzss-11-5-direct`, `ws-planar-rle`, `ws-lzss-token-be`), added grayscale palette fallbacks and per-asset `inline_palettes` preservation, refined `formatkit.asset-map.v1` kind inference, hardened `code_mods` spec parsing / padding overlap / BPS splicing, and added clean broken-pipe handling in `swankit-cli`.

## [0.2.6] - 2026-12-09

### Fixed
- **Schema Bridge & Save Validation (`ws-saves`, `swankit`, `ws-assets`)**: Fixed schema diff typing, repair guard validation, slot activation, and raw-byte blank checks.

### Changed
- **Dependencies**: Upgraded workspace dependencies to `formatkit` `=0.2.3`.

## [0.2.5] - 2026-12-08

### Changed
- **Declarative Save Schemas (`ws-saves`)**: Migrated all 193 WonderSwan save-game titles onto `formatkit-schema` `=0.2.2` with declarative `schema_rules`, retiring `generated/records.rs` and the Python-AST save interpreter while maintaining 193/193 differential parity.
- **Asset Maps & WASM (`ws-assets`, `swankit-wasm`)**: Upgraded workspace dependencies to `formatkit` `=0.2.2` and added `ws.data.schema` support.

## [0.2.4] - 2026-12-05

### Added
- **Container Framing (`ws-assets`)**: Generalized `codec_params.header_bytes` and added `codec_params.trailer_bytes` across all non-`raw` codecs (preserving internal per-plane `header_bytes` behavior for 2-plane `ws-lzss-bandai-g`) to strip fixed-size container headers/trailers before codec decoding and re-attach them verbatim on replacement (or zero-pad in standalone `encode_payload`).
- **Formatkit Asset Maps (`ws-assets`)**: Added `mapping.params.codec_header_bytes` and `mapping.params.codec_trailer_bytes` mappings into `codec_params.header_bytes` / `codec_params.trailer_bytes`, keeping `mapping.params.format.header_bytes` / `format.trailer_bytes` (post-decompression framing) unambiguous and unchanged.
- Updated `docs/asset-map.schema.json` and added unit and `formatkit.asset-map.v1` integration tests covering container framing decode, bounds checks, standalone zero-padding, and dual outer/inner framing replacement round-trips.

## [0.2.3] - 2026-12-05

### Added
- **Asset Format (`ws-assets`)**: Added optional `format.header_bytes` (symmetric twin of `format.trailer_bytes`) to strip fixed-size leading header prefixes from decoded streams before typed `format.header`, tile/tilemap/palette validation (including palette `hi_nibble`, `mono-lut` nibble bounds, and `palette_index` sub-palette counts), and rendering, while preserving and re-prepending the original leading bytes verbatim on replacement (or zero-padding in standalone `encode_payload`).
- **Typed Inline Length Headers (`ws-assets`)**: Expanded `format.header` to support `u16-tile-count`, `u16-word-count`, `u16-byte-length`, and `u8-width-height` alongside `u16-count` and `u16-width-height`, automatically rewriting count headers when payload sizes change on replacement.
- **Formatkit Asset Maps (`ws-assets`)**: Merged inferred `format_id` fields (`bpp`, `layout`, `palette_format`, `sample_format`, `text_format`, non-default `entry`) when `mapping.params.format` specifies partial overrides such as `header_bytes` or `trailer_bytes`, and accepted top-level `header_bytes`/`trailer_bytes` fallbacks in `mapping.params`.
- Added unit and `formatkit.asset-map.v1` integration tests covering `header_bytes`, `trailer_bytes`, combined framing bounds checks, palette verification gates, and typed inline headers.

## [0.2.2] - 2026-12-05

### Added
- **Compression (`ws-compress`, `ws-assets`, `swankit`, `swankit-cli`)**: Expanded codec coverage from `62` to `65` compression codecs:
  - `ws-rle-bit7-ff` (`ws.codec.rle-bit7-ff`): headerless bit-7 PackBits-style byte RLE (`0x00..=0x7F` literal `1..=128`, `0x80..=0xFE` repeat `2..=128`, `0xFF` terminator) with deterministic encoder.
  - `ws-lzss-token-be-msb11` (`ws.codec.lzss-token-be-msb11`): 4-byte `00 00 <u16_be token_count>` header LZSS with MSB-first 8-bit flag bytes, 2-byte short (`3..=18`) and 3-byte extended (`3..=258`) 11-bit direct-distance matches, and deterministic encoder.
  - `ws-planar-rle-len16` (`ws.codec.planar-rle-len16`): 2-byte `u16_le` 8-byte-aligned compressed-length header followed by 2-plane `0xFF 0xFF`-terminated bitplane RLE interleaved into 2bpp planar tiles, with deterministic encoder.
- **Asset Format (`ws-assets`)**: Added optional `format.trailer_bytes` support so decoded streams with a fixed trailing footer (e.g. `16*N + 2` byte tile payloads with `trailer_bytes: 2`) strip the trailer before tile/tilemap length validation and rendering, and preserve/re-append it on replacement.
- Expanded 65-codec lockstep round-trip, adversarial malformed-stream, `formatkit.asset-map.v1`, and `trailer_bytes` unit tests.

## [0.2.1] - 2026-12-05

### Added
- **Compression (`ws-compress`, `ws-assets`, `swankit`, `swankit-cli`)**: Expanded codec coverage from `60` to `62` compression codecs:
  - `ws-huffman-lsb-table256` (`ws.codec.huffman-lsb-table256`): static 256-symbol LSB-first Huffman codec backed by an external flat `256 x 3`-byte `{code: u16_le, bit_len: u8}` code table via `dict` / `dict_offset` / `dict_length`, with `0xFF` stream termination, 2-byte escape prefixes (`0xD0..=0xEF`, `0xF6`), and deterministic `floor(total_bits / 8) + 1` zero-padded encoding.
  - `ws-map-row-rle` (`ws.codec.map-row-rle`): row-deduplicated PackBits-RLE 2D tilemap codec (`<width: u16_le, height: u16_le> + height x u16_le` row pointers relative to `+4`) with deterministic first-occurrence row deduplication encoder.
- Expanded 62-codec lockstep round-trip, adversarial malformed-stream, and `formatkit.asset-map.v1` integration tests.

### Changed
- **`ws-lz77-var8-msb`**: Added backwards-compatible support for truncated final flag groups (`1 <= k <= 7` symbols when all `8 - k` unused low flag bits are zero), preserving exact compatibility on full 8-symbol groups and carrier-padded streams.

## [0.2.0] - 2026-12-05

### Added
- **Compression (`ws-compress`)**: Expanded codec coverage to `60` compression codecs across LZSS, LZ, RLE, Huffman, DPCM, tile, and map families, including external ROM dictionary support (`dict_offset` / `dict_length` for `ws-rowdict-rle` and `ws-tiledict-rle`), hash-chain LZ matching, and adversarial round-trip coverage.
- **Sound (`ws-sound`, `swankit-cli`, `swankit-wasm`)**: Integrated `33` PSG/PCM sound drivers with cycle-timed WAV synthesis, DC blocker, configurable fade-out, channel mute mask, WASM-safe BGM synthesis, and `swankit sound list`, `swankit sound render`, and batch `swankit sound render-all` CLI subcommands.
- **Save definitions (`ws-saves`, `ws-save`)**: Expanded embedded save catalog to `194` verified definitions across internal EEPROM, cartridge EEPROM, and SRAM with deflate-compressed bundling, audited field constraints, copy-group mirroring, and tightened format recognition.
- **Asset maps & formats (`ws-assets`, `swankit-cli`)**:
  - `formatkit.asset-map.v1` dual-schema support (`free_space`, `shared`, `references`, `reserved_capacity`, `relations`) and `swankit map convert`.
  - Strict `map verify` P0-A..F validation gates covering palette bounds, `free_space` integrity, offsets, and asset-map invariants.
  - `ws.palette.rgb444-4color` 4-color RGB444 palette format with nearest-nibble rounding and in-place swatch rendering.
  - External ROM dictionary parameters (`dict_offset`, `dict_length`) for dictionary-backed compressed assets.
  - Parameterized `ws.text.script-sjis` text format with O(N) scanning.
  - Typed `replace_asset_with_kind` replacement path.
- **WebAssembly (`swankit-wasm`)**: Added WebAssembly bindings for ROM inspection, asset preview/replacement, composite tilemap rendering, save editing, BGM WAV synthesis, and IPS patching.
- **CLI contracts**: Added `build-identity` and `capabilities` (`formatkit.capabilities.v1`) JSON contract commands.

### Changed
- Upgraded workspace dependency pins to `formatkit` `0.1.20` and adopted shared `HashMatcher`, `encode_flag_lzss`, `MsbBitCursor::read_checked`, `FixedRecordTableSpec`, RGB444/swatch, CRC-32, Shift-JIS/JIS0201, and codec primitives.
- Enforced `#![forbid(unsafe_code)]` across safe Rust crates and zero clippy warnings (`-D warnings`) across all workspace targets.
- Expanded automated test suite to `889+` passing workspace tests.

## [0.1.0] - 2026-11-15

- Initial public release of `swankit` CLI, Rust workspace crates, and Python bindings.
