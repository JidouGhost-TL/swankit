# Changelog

All notable changes to `swankit` are documented in this file.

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
