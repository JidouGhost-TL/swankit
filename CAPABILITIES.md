# swankit Capabilities

Generated from `swankit capabilities --json` (`formatkit.capabilities.v1`).

- **Tool:** `swankit` `0.2.7`
- **FormatKit:** `0.2.3`
- **Save engines:** `swankit-save-def/1`, `swankit-save-def/2`
- **Patch formats:** `ips`, `bps`

## Supported Formats

| Format ID | Category | Tier | Capabilities | Notes |
| --- | --- | ---: | --- | --- |
| `ws-rom` | `rom` | 2 | `parse`, `decode` | WonderSwan and WonderSwan Color cartridge footer, metadata, banked address mapping, and checksum verification |
| `ws-lz-rle-7f` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Bounded LZ/RLE 0x7F stream decoder and deterministic encoder |
| `ws-lz-bits-16` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit flag LZ stream decoder and deterministic encoder |
| `ws-lzss-12` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 12-bit distance LZSS stream decoder and deterministic encoder |
| `ws-lzss-u16-zero` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Zero-terminated 16-bit flag LZSS stream decoder and deterministic encoder |
| `ws-okumura-lzss` | `compression` | 1 | `parse`, `decode`, `reproduce`, `author` | Okumura-style ring-buffer LZSS stream decoder and deterministic encoder |
| `ws-lz-u8-zero` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Zero-terminated 8-bit flag LZ stream decoder and deterministic encoder |
| `ws-lz-word16-msb` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | MSB 16-bit word-flag LZ stream decoder and deterministic encoder |
| `ws-lz-word-counted` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Word-counted LZ stream decoder and deterministic encoder |
| `ws-lzss-12-ext` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | External-length 12-bit LZSS stream decoder and deterministic encoder |
| `ws-flag16-distance11` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit flag, 11-bit distance LZ stream decoder and deterministic encoder |
| `ws-mask16-fill` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit mask fill stream decoder and deterministic encoder |
| `ws-lz-command16-lsb` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | LSB 16-bit command LZ stream decoder and deterministic encoder |
| `ws-lzss-msb-distance12` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | MSB 12-bit distance LZSS stream decoder and deterministic encoder |
| `ws-lzss-be-units` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Big-endian unit-framed LZSS stream decoder and deterministic encoder with provenance |
| `ws-rle-77ee` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Escape-byte word and byte RLE stream decoder and deterministic encoder |
| `ws-rle-pcm-00` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Zero-escaped byte RLE stream decoder and deterministic encoder for 8-bit PCM |
| `ws-counted-word-lz` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Word-aligned counted-command LZ stream decoder and deterministic encoder |
| `ws-dpcm-6bit` | `compression` | 2 | `parse`, `decode`, `author` | 6-bit packed signed DPCM audio stream decoder and deterministic encoder (lossy quantization) |
| `ws-lzss-11-5` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 2 KiB ring-buffer 11-bit position and 5-bit length LZSS stream decoder and encoder |
| `ws-planar-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Bitplane-split 0xFFFF-terminated tile RLE stream decoder and deterministic encoder |
| `ws-lzss-token-be` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Big-endian token-counted bit-flag LZSS stream decoder and deterministic encoder |
| `ws-nibble-lzss-ring8` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 4-bit nibble MSB-bitstream 256-entry ring-buffer LZSS stream decoder and deterministic encoder |
| `ws-byte-lzss-ring8` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 8-bit byte MSB-bitstream 256-entry ring-buffer LZSS stream decoder and deterministic encoder |
| `ws-zero-rle16` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit little-endian zero-run RLE stream decoder and deterministic encoder |
| `ws-lz-tile-7b` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 7-bit literal and back-reference 4bpp tile LZ stream decoder and deterministic encoder |
| `ws-dpcm-4bit-nibble` | `compression` | 2 | `parse`, `decode`, `author` | 4-bit nibble-delta DPCM audio stream decoder with hold RLE and deterministic encoder (lossy quantization) |
| `ws-lz-rle-pat` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Byte-tagged literal, pattern-repeat, 10-bit LZ77, and RLE fill stream decoder and encoder |
| `ws-lzss-bandai-g` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Length-prefixed LSB-flag 11-bit distance single-plane and 2-plane LZSS stream decoder and encoder |
| `ws-rle16-bit15` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit little-endian word RLE (bit 15 repeat) stream decoder and deterministic encoder |
| `ws-tile-xor-pack` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Tile-level bitmask and XOR-delta stream decoder and deterministic encoder |
| `ws-lzss-11-5-direct` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Direct-distance 11-bit offset and 5-bit length LZSS stream decoder and deterministic encoder |
| `ws-huffman-static` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Static binary Huffman stream decoder and deterministic encoder with external tree table |
| `ws-rle-lz4-cmd` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 4-mode byte-command literal, RLE, and 8/16-bit LZ stream decoder and deterministic encoder |
| `ws-word-rle-00` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit little-endian word RLE (bit 15 literal) stream decoder and deterministic encoder |
| `ws-dpcm-4bit-sm` | `compression` | 2 | `parse`, `decode`, `author` | 4-bit sign-magnitude scaled DPCM audio stream decoder and deterministic encoder (lossy quantization) |
| `ws-wave-4bit-packed` | `compression` | 2 | `parse`, `decode`, `author` | 4-bit packed unsigned wavetable-streamed PCM audio decoder and deterministic encoder (lossy quantization) |
| `ws-tilemap-2bit` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 2-bit MSB-first delta/repeat/literal 16-bit tilemap stream decoder and deterministic encoder |
| `ws-lzss-12-4-msb` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | MSB-first bitstream 12-bit ring position and 4-bit length LZSS decoder and deterministic encoder |
| `ws-strided-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Plane-strided RLE stream decoder and deterministic encoder with per-plane zero terminators |
| `ws-dict16-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-byte FIFO dictionary and repeat-last-byte MSB-first bitstream decoder and deterministic encoder |
| `ws-lz44` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 1-byte-token 4-bit distance and 4-bit length LSB-flag LZ77 decoder and deterministic encoder |
| `ws-rle2-double-byte` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Double-byte trigger RLE (single-plane and 2-plane split-word) stream decoder and deterministic encoder |
| `ws-rle-word-7b` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Byte-tagged 16-bit little-endian word RLE stream decoder and deterministic encoder with zero terminator |
| `ws-word-rle-flag` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Flag-prefixed 16-bit word RLE (literal, repeat, increment, decrement) stream decoder and deterministic encoder |
| `ws-lzs2` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | LZS2 16-byte framed MSB 12-bit distance LZSS container decoder and deterministic encoder |
| `ws-lzss-u8-neg12-zero` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | LSB-first 8-bit flag LZSS with negated 12-bit distance and 0x0000 EOF token |
| `ws-lz77-var8-msb` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Variable bit-split 8-bit token LZ77 with MSB-first flag groups and 16-bit header |
| `ws-lz-bit8-msb` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | MSB-first bitstream 8-bit distance and 8-bit length LZ77 with 0-distance EOF |
| `ws-lz16-cmd-neg16` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit word-command LZ77 with u16 compressed length, signed 16-bit relative offset, and 0x0000 EOF |
| `ws-lzss-ring16` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-byte ring-buffer 4-bit ring-index and 4-bit length LSB-flag LZSS decoder and deterministic encoder |
| `ws-lz-cmd8-d12-zero` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Headerless zero-terminated byte-command LZ77 with 12-bit distance, short/long matches, and deterministic encoder |
| `ws-nibble-eg1-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 4-bit nibble Exp-Golomb(1) RLE with u16_le length header, MSB-first bitstream, and deterministic encoder |
| `ws-tile-2x2-bits` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 2-bit-opcode LSB-first bitstream 2x2-pixel 4bpp tile codec and deterministic encoder |
| `ws-map-pair24-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 24-bit pair-RLE 16x16 10-bit tile index grid codec with solid-fill mode and deterministic encoder |
| `ws-map-word16-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit word-RLE 16x16 10-bit tile index grid codec with solid-fill mode and deterministic encoder |
| `ws-tilemap-word-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit repeat/increment/literal word-RLE tilemap codec with packed (w,h,flags) header and deterministic encoder |
| `ws-rowdict-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Banked 4-byte 4bpp tile-row dictionary RLE codec with repeat/increment runs and deterministic encoder |
| `ws-tiledict-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 32-byte 4bpp tile dictionary RLE codec with repeat/increment/literal 14-bit index commands and deterministic encoder |
| `ws-unary16-lz-rle-inc` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 16-bit LSB flag-word unary-prefix LZ77, RLE fill, and incrementing-run codec with deterministic encoder |
| `ws-nibble-word-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 8-mode MSB-first nibble-stream 16-bit word RLE/packing codec with 9-byte header and deterministic encoder |
| `ws-huffman-lsb-table256` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Static 256-symbol LSB-first Huffman codec backed by an external 256x3B code table with deterministic encoder |
| `ws-map-row-rle` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Row-deduplicated PackBits-RLE 2D tilemap codec with 16-bit row pointer table and deterministic encoder |
| `ws-rle-bit7-ff` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Headerless bit-7 PackBits-style byte RLE terminated by 0xFF with deterministic encoder |
| `ws-lzss-token-be-msb11` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | Token-counted big-endian header LZSS with MSB-first 8-bit flags, 2B/3B 11-bit direct-distance matches, and deterministic encoder |
| `ws-planar-rle-len16` | `compression` | 2 | `parse`, `decode`, `reproduce`, `author` | 2-plane 0xFF 0xFF-terminated bitplane RLE with u16_le 8-byte-aligned compressed-length header and deterministic encoder |
| `ws-tile-2bpp` | `gfx` | 2 | `parse`, `decode`, `reproduce`, `edit` | 2bpp planar 8x8 tiles (monochrome and 4-color palettes) |
| `ws-tile-4bpp-planar` | `gfx` | 2 | `parse`, `decode`, `reproduce`, `edit` | 4bpp planar 8x8 WonderSwan Color tiles |
| `ws-tile-4bpp-packed` | `gfx` | 2 | `parse`, `decode`, `reproduce`, `edit` | 4bpp packed 8x8 WonderSwan Color tiles |
| `ws-mono-palettes` | `gfx` | 2 | `parse`, `decode` | Monochrome shade lookup tables and 8-palette register decoding |
| `ws-color-palettes` | `gfx` | 2 | `parse`, `decode` | 12-bit BGR444 color palette tables (16 palettes x 16 colors) |
| `ws-screen-map` | `gfx` | 2 | `parse`, `decode` | 32x32 16-bit background screen map entries |
| `ws-sprite-table` | `gfx` | 2 | `parse`, `decode` | 32-bit OAM sprite table entries |
| `ws-display-snapshot` | `gfx` | 2 | `parse`, `decode` | 64 KiB RAM + 256-byte I/O port display snapshot renderer (hardware and diagnostic profiles) |
| `ws-character-map` | `text` | 2 | `parse`, `decode`, `reproduce`, `edit` | Data-defined character maps (swankit-charmap/1) with control codes and shift pages |
| `ws-text-table` | `text` | 2 | `parse`, `decode`, `reproduce`, `edit` | Definition-driven fixed, delimited, and pointer-table string extraction and re-encoding |
| `ws-font-strip` | `text` | 2 | `parse`, `decode` | Bitmap tile font atlas extraction from ROM definitions |
| `ws-sound.wave` | `audio` | 2 | `parse`, `decode` | 4-bit packed hardware wave RAM banks and channel waveforms |
| `ws-sound.unsigned-pcm` | `audio` | 2 | `parse`, `decode` | 8-bit unsigned hardware PCM sample streams and 24 kHz WAV preview rendering |
| `ws-sound.signed-pcm` | `audio` | 2 | `parse`, `decode` | 8-bit signed PCM sample streams and WAV rendering |
| `ws-sound.byte-sequence` | `audio` | 2 | `parse`, `decode` | Byte-oriented sound driver sequence decoding and preview rendering |
| `ws-sound.cell-sequence` | `audio` | 2 | `parse`, `decode` | Cell-oriented sound driver sequence decoding and WAV/event rendering |
| `ws-sound.sdk-sequence` | `audio` | 3 | `parse`, `decode` | SDK sound driver bank discovery, sequence decoding, and hardware-matched WAV/event rendering |
| `ws-patch-ips` | `patch` | 2 | `parse`, `decode`, `reproduce`, `edit`, `author` | IPS binary patch creation, validation, and policy-checked application with RLE and EOF truncation |
| `ws-patch-bps` | `patch` | 2 | `parse`, `decode`, `reproduce`, `edit`, `author` | BPS1 binary patch creation, CRC-32 validation, and SourceRead/TargetRead/SourceCopy/TargetCopy application |
| `ws-save-image` | `save` | 2 | `parse`, `decode`, `edit` | Cartridge SRAM/EEPROM and internal EEPROM media geometry and checksum verification |
| `ws-defined-save` | `save` | 2 | `parse`, `decode`, `reproduce`, `edit` | Declarative save definitions (swankit-save-def/1, swankit-save-def/2) for field decode, checked edits, and transactional repair |
| `ws-asset-map` | `assets` | 2 | `parse`, `decode`, `reproduce`, `edit` | Per-ROM declarative asset maps for verification, extraction, checked replacement, relocation, and discovery |
| `ws-link-relay` | `link` | 2 | `parse`, `decode`, `reproduce` | Unix serial byte-stream relay across TCP, stdio, exec, raw device, and WonderGate endpoints |
| `ws-wondergate` | `wondergate` | 3 | `parse`, `decode`, `reproduce`, `author` | WonderGate adapter framing, excomm adapter, wire tap decoder, and local HTTP/BPL service emulation |
