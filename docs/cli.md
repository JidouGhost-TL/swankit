# CLI reference

Complete reference for the `swankit` command-line interface. For end-to-end walkthroughs, see the [Swankit CLI examples on the WonderSwan wiki](https://jidoughost-tl.github.io/wonderswan-wiki/guides/swankit-examples).

## Command index

| Section | Commands |
| --- | --- |
| [Install and global options](#install-and-global-options) | `--version`, `--help`, `capabilities` |
| [Cartridge facts, checksum, and detection](#cartridge-facts-checksum-and-detection) | `info`, `checksum`, `detect` |
| [Mapped assets, strings, and batch modding](#mapped-assets-strings-and-batch-modding) | `map verify`, `map markdown`, `map convert`, `assets verify`, `assets extract`, `assets export`, `assets strings`, `assets tile-usage`, `assets resolve-table`, `assets replace`, `assets replace-batch`, `assets discover` |
| [Tiles, PPU layer split, and snapshots](#tiles-ppu-layer-split-and-snapshots) | `tiles`, `ppu split` |
| [Text and fonts](#text-and-fonts) | `extract text`, `extract font` |
| [Patches](#patches) | `patch create`, `patch apply` |
| [Saves](#saves) | `save decode`, `save set`, `save fix` |
| [Codecs](#codecs) | `extract codec` |
| [Sound](#sound) | `sound list`, `sound render`, `sound render-all`, `sound sdk-discover`, `sound sdk-render`, `sound cell-render`, `extract sound` |
| [Common format search](#common-format-search) | `assets search`, `assets search-corpus` |
| [Advanced and plumbing](#advanced-and-plumbing) | `link`, `wg-server`, `wg-adapter`, `wg-decode`, `interop`, offline packets |

---

## Install and global options

Download the CLI archive for your platform from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases) or build from source with `cargo build -p swankit-cli --locked`. The examples below assume `swankit` is on your `PATH`.

- `--help`: Print command or subcommand syntax (for example, `swankit extract sound --help`).
- `--version` / `-V`: Print the package version. Add `--json` to emit the `formatkit.build-identity.v1` JSON contract.
- `capabilities [--json]`: List supported formats (`formatkit.capabilities.v1`).

Hardware interpretation comes from the format crates and [hardware rules](hardware.md). Extraction definitions supply offsets and formats; `swankit` never guesses a game from a filename.

### Global flags and `--json` automation contract

| Flag / Convention | Behavior |
| --- | --- |
| `--json` | Emit structured machine-readable JSON on `stdout`. On failure, emit a single JSON object with an `error` string on `stderr` and exit with status `1` (plain mode prints readable errors). |
| `--output PATH` / `-o PATH` | Required for binary artifacts; text and sound commands can write JSON to `--output` or print to `stdout`. |
| `--force` | Allow overwriting an existing output file (or overriding text line-limit errors during asset replacement). Without `--force`, existing destinations are never overwritten. |
| Exit codes | `0` on success, non-zero (`1`) on errors or failed verification. Detecting unknown or ambiguous bytes succeeds (`selected: null` with a `candidates` list); a file read error aborts the command. |
| Arguments & numbers | Paths and arguments must be UTF-8. Use `--` before positional paths starting with `--`. Numeric options accept decimal or `0x` hexadecimal; JSON numbers are decimal. |
| Input bounds | Individual file reads are capped at 64 MiB and JSON definitions at 4 MiB. |

Always keep original files intact and write edits to a separate destination.

---

## Cartridge facts, checksum, and detection

```sh
swankit info cartridge.wsc
swankit info cartridge.wsc --json
swankit checksum cartridge.wsc --json
swankit checksum cartridge.wsc --fix --output fixed.wsc --json
swankit detect cartridge.ws save.eeprom update.ips --json
```

- **`info ROM [--json]`**: Reads the WonderSwan ROM footer and reports publisher, reset address, orientation, bus width, ROM cycles, save declaration, actual and declared sizes, and checksum status. Checksum and declared-size mismatches remain visible facts. JSON output uses numeric codes rather than presentation hex.
- **`checksum ROM [--fix] [--output OUT] [--force] [--json]`**: Verifies the 16-bit WonderSwan footer checksum (sum of all bytes preceding the final two bytes modulo 65,536). With `--fix`, writes the recomputed checksum to `--output OUT` (or in place with `--force`).
- **`detect FILE... [--context CONTEXT.json] [--name LOGICAL_NAME] [--json]`**: Classifies inputs by content probes without trusting file extensions. Headerless codecs, tiles, text, and driver sequences have no global probe and require an explicit definition. Candidate lists and confidence labels expose ambiguity; save media interpretations and semantic definition candidates are reported separately because a size match alone cannot authorize an automatic edit.

---

## Mapped assets, strings, and batch modding

All `map` and `assets` commands accept both `formatkit.asset-map.v1` and legacy `swankit-asset-map/1` maps. See [asset maps and replacement](asset-maps.md) for the schema, extent/capacity rules, text framing, and relocation policy.

Replacement requires a ROM of at least 64 KiB (65,536 bytes); smaller mapped buffers can verify and extract. Replacement always recomputes the final two ROM footer checksum bytes (little-endian sum of all preceding bytes modulo 65,536).

```sh
swankit map verify cartridge.wsc assets.json --json
swankit map markdown assets.json
swankit map convert --in legacy.json --out universal.json --to formatkit-v1 --rom cartridge.wsc

swankit assets verify cartridge.wsc assets.json --json
swankit assets extract cartridge.wsc assets.json extracted [--upright] [--force] [--json]
swankit assets export cartridge.wsc --asset-map assets.json -o extracted [--upright] [--force] [--json]
swankit assets strings cartridge.wsc assets.json --id message \
  [--terminator 00] --output message.strings.json [--force] [--json]
swankit assets tile-usage cartridge.wsc assets.json --id bg_map [--upright] [--json]
swankit assets resolve-table cartridge.wsc table-def.json \
  --output receipt.json [--map-out candidate-map.json] [--force] [--json]
swankit assets replace cartridge.wsc assets.json --id message \
  --from extracted/message.txt --text-framing lf \
  -o edited.wsc --map-out edited-assets.json [--allocate] [--upright] [--ips patch.ips] [--force] [--json]
swankit assets replace-batch cartridge.wsc assets.json --spec edits.json \
  -o edited.wsc --map-out edited-assets.json [--allocate] [--upright] [--allow-overlap] [--force] [--json]
```

### Verification and inspection (`map` vs `assets`)

- **`map verify ROM MAP [--json]`**: Checks ROM identity (`rom_sha256` and `total_bytes`), per-entry slice bounds and `sha256` when present, and test-decodes every `mapped` entry, reporting mapped bytes and ROM coverage.
- **`assets verify ROM MAP [--json]`**: Runs full asset-map verification — checking that every asset decodes and renders or parses, all ranges lie inside the ROM, ranges overlap only where declared, free space lies outside assets and holds its declared fill, and every reference matches its encoded target offset. Reports mapped bytes by kind and confidence; exits non-zero on any error.
- **`map markdown MAP`**: Prints a Markdown summary table of the map's entries.
- **`map convert --in MAP --out OUT [--to v1|formatkit-v1] [--rom ROM] [--force]`**: Converts between `swankit-asset-map/1` and `formatkit.asset-map.v1`.
- **`assets tile-usage ROM MAP (--id ID | --tilemap ID) [--upright] [--json]`**: Audits how many tilemap cells reference each tile index, separating shared tiles (`count > 1`) from unique tiles (`count == 1`). Passing `--upright` rotates reported `(col, row)` coordinates 90 degrees CCW on vertical ROMs to match `--upright` extracted PNGs.

### Extraction (`assets extract` vs `assets export`)

- **`assets extract ROM MAP OUTDIR [--upright] [--force] [--json]`** and **`assets export ROM --asset-map MAP -o OUTDIR [--upright] [--force] [--json]`**: Both export all mapped assets to `OUTDIR` with identical output safety, `--upright`, `--force`, and `--json` behavior. Use `extract` for positional arguments or `export` when passing `--asset-map` and `-o` explicitly.
- **`--upright`**: Rotates rendered tile, font, sprite, tilemap, and screen PNGs 90 degrees CCW on extract (and 90 degrees CW on replace) when the ROM header declares vertical orientation (a no-op on horizontal ROMs).

### Delimited strings (`assets strings`)

`assets strings ROM MAP --id ID [--terminator HEX] [--output FILE.strings.json] [--force] [--json]` splits a delimited text asset into indexed `swankit.strings/1` records (`index`, `offset`, `rom_offset` when uncompressed, `max_bytes`, `nul_count`, `orig`, `text`) using the asset's configured text decoder (`shift-jis`, `ascii`, `charmap`, or `script-sjis`).

- `--terminator HEX`: 1- or 2-byte hexadecimal record terminator (default `00`; accepts e.g. `ff`, `ffff`, `0xff`).
- Omit `--output` to print the JSON document to `stdout`, or pass `--output FILE.strings.json` (with optional `--json` for a concise receipt).

Passing a `.strings.json` file (or any JSON document with `"schema": "swankit.strings/1"`) to `assets replace --from` or `assets replace-batch` applies record-level patching against the original decoded payload. Partial `records` lists match by `index` and leave untouched records bit-for-bit identical:

- `"mode": "in-place"` (default): Fails with `index`, `encoded_bytes`, and `max_bytes` if any edited record overflows its slot; auto-pads shorter records with `"pad": "nul"` (`0x00`, default) or `"space"` (`0x20`, overrideable per record) so every record offset stays invariant.
- `"mode": "sequential"`: Reassembles all records back-to-back with their original terminators (no per-record `max_bytes` cap) and delegates placement or whole-asset relocation into `free_space` (when `references_complete: true`) to the standard replacement pipeline.
- `"mode": "repack"`: Packs variable-length records back-to-back with single terminators, delegates placement/relocation, and optionally rewrites a declared `pointer_table` (`{"offset", "width", "endian", "base"}`) with each record's final offset relative to the placed bank base.

### Replacement and batch modding (`assets replace` and `assets replace-batch`)

`assets replace` takes the asset's decoded form via `--from`:
- `.png` for supported images (tile sheets, font sheets, tilemaps, palette swatches)
- `.txt` for single mapped strings (see text framing below)
- `.strings.json` for `swankit.strings/1` record-level text patches
- `.json` for `ws.data.schema` structured data edits
- Any other extension (such as `.bin`) supplies raw decoded payload bytes directly (including encoded character/control bytes and terminators; omit `--text-framing`). Compressed assets are re-encoded by their codec.

Key replacement flags:
- `--allocate`: When editing a tilemap PNG, if multiple cells sharing the same tile receive different pixel edits, allocates new tiles from declared `free_tiles` space and rewrites those tilemap cells. Without `--allocate`, conflicting edits to a shared tile are refused.
- `--text-framing lf`: Applies only to `.txt` replacement of text assets. Each exported `.txt` contains one decoded string plus one framing LF. Default `.txt` import strips one optional final LF and then one optional CR (preserving legacy CRLF handling, which can drop a content CR). `--text-framing lf` strips only one optional final LF and preserves all remaining CR/LF characters.
- `--upright`: Rotates vertical-ROM PNGs 90 degrees CW before encoding.
- `--ips PATCH`: Writes an IPS patch against the input ROM.
- `--map-out MAP`: Writes the updated asset map (identity, offsets, `reserved_capacity`, free space). Always keep each output ROM paired with its returned map.

`assets replace-batch` applies multiple asset replacements and optional code mods in one atomic pass and recomputes the ROM footer checksum once. `--spec` points to a JSON file in array form (`[{"id": "ASSET_ID", "input": "file.png"}]`) or wrapped form:

```json
{
  "code_mods": [
    {"label": "nop_check", "offset": "0x1234", "bytes": "90 90", "expected": "74 05"},
    {"label": "hook", "patch": "patches/hook.bps"}
  ],
  "replacements": [
    {"id": "ASSET_ID", "input": "file.png"}
  ],
  "order": "code-mods-first",
  "allow_overlap": false
}
```

- Aliases: `"from"` for `"input"`, `"patches"` or `"hunks"` for `"code_mods"`, and `"name"` for `"label"`.
- Per-entry replacement options: `"upright"` (bool) and `"text_framing"` (`"lf"`).
- Raw byte hunks accept `"offset"` as a hex string (`"0x..."`) or integer, `"bytes"` and optional `"expected"` as hex strings (with optional spaces) or byte arrays, and abort if `"expected"` does not match the ROM bytes at `"offset"`.
- Patch entries accept `.ips` or `.bps` (`BPS1`) files.
- Execution order defaults to `"code-mods-first"` (or `"replacements-first"`). Any byte-range collision between a code mod and a queued asset replacement fails cleanly unless `--allow-overlap` (or `"allow_overlap": true`) is set. JSON output includes both `code_mods_applied` and `replacements`.

### Table coordinate resolution (`assets resolve-table`)

```sh
# Write a JSON resolution receipt:
swankit assets resolve-table cartridge.wsc table-def.json --output receipt.json --json

# Also project a raw asset map (fails before writing either file if banked resolution is ambiguous):
swankit assets resolve-table cartridge.wsc table-def.json \
  --output receipt.json --map-out candidate-map.json --force --json
```

Resolves explicitly supplied table definitions (up to 1 MiB) against a verified ROM identity (`sha256` and byte `size`) and writes a JSON receipt to `--output`. Accepts two schemas — see [table parameters](table-parameters.md) for full field definitions and validation rules:

- **`swankit-table-parameters/1`**: Resolves banked CPU segment/offset coordinates (`source_segment`, `source_base`, `route`, and `explicit` or `retained-code` bank `context`) into exact file slices using ROM geometry and mapper rules. Writes a `swankit-table-resolution/1` receipt containing normalized bank contexts, CPU ranges, `decision`, and distinct `slices` (file offsets, lengths, and SHA-256 digests).
- **`swankit-fixed-stride-table/1`**: Parses a flat fixed-stride table of little-endian 32-bit offsets (`explicit-u32` or `sequential-until` sizes) relative to a data window, and optionally reports uniform padding gaps (`padding_min_bytes`). Writes a `swankit-fixed-stride-table/1` receipt containing `entries` and `padding`.

Key flags and behavior:
- `--output RECEIPT`: Required; writes the pretty-printed JSON resolution receipt.
- `--map-out MAP`: Projects a raw (`codec: "raw"`, `kind: "other"`, `references_complete: false`) asset map when the result is unambiguous: a single contiguous file slice for `swankit-table-parameters/1`, or disjoint nonempty ranges outside the source table for `swankit-fixed-stride-table/1`. Ambiguous banked resolutions succeed as a receipt (`"decision": "ambiguous"`) and refuse `--map-out`.
- `--force`: Allows overwriting existing output files (never inputs).
- `--json`: Prints the full resolution JSON receipt to `stdout` instead of a one-line summary.

### Trace-driven draft discovery (`assets discover`)

```sh
swankit assets discover ROM EVIDENCE -o MAP [--report REPORT] [--force] [--json]
```

Consumes normalized `swankit-discovery-evidence/1` data prepared by `tools/discover-assets.py` (snapshots, runtime source groups, decompile references, and external family profiles). See [asset families](asset-families.md) for the data contract and limits. Verified drafts preserve uncertainty and do not establish exhaustive references or free space; new grammar witnesses outside the current codec enum remain labeled in the report sidecar.

---

## Tiles, PPU layer split, and snapshots

### Tile atlases and display snapshots (`tiles`)

```sh
swankit tiles cartridge.wsc --offset 0x1000 --length 0x400 \
  --format 2bpp --columns 16 --scale 2 --output tiles.png
swankit tiles display.snapshot --snapshot --color --output screen.png
swankit tiles display.snapshot --snapshot --profile java --output diagnostic.png
swankit tiles display.snapshot --snapshot --line-ports ports.bin --color --output raster.png
```

- **Tile atlases**: `--length` and `--format` (`2bpp`, `4bpp-planar`, or `4bpp-packed`) are required; `--offset` and `--length` select complete source tiles. `--columns` defaults to `16` and `--scale` defaults to `1`. Atlases use an explicit diagnostic grayscale palette (index zero white), not a guessed ROM palette.
- **Snapshots**: A snapshot is exactly 65,536 RAM bytes followed by 256 port bytes. `--color` selects color hardware; absence selects monochrome. The default `hardware` profile and optional `java` diagnostic profile preserve documented rendering policy differences. Snapshots use the actual palette in RAM/ports.
- **Per-scanline ports (`--line-ports PORTS`)**: Accepts 144 consecutive 256-byte port rows (one per visible scanline) and composes them over the snapshot's RAM image. Captures scroll/window/register changes; intra-frame palette RAM and tile updates still require additional RAM evidence. Pass `--color` for a color hardware capture. (`tools/capture-scenes.lua` can capture states, RAM, ports, screenshots, and with `RASTER=1` scanline ports through the emulator debugger API.)
- **PNG output**: RGBA allocations are capped at 64 MiB. The built-in PNG writer emits standard RGBA8, filter zero, noninterlaced PNGs with stored DEFLATE blocks ([PNG specification](https://www.w3.org/TR/png-3/)).

### PPU layer split (`ppu split`)

```sh
swankit ppu split --ram ram.bin --ports ports.bin -o out_dir [--force] [--json]
```

Splits a live WonderSwan Work RAM dump (`>= 16 KiB` for Mono or `64 KiB` for Color) and a 256-byte I/O port dump into four `224x144` RGBA PNGs inside `out_dir`:

- `composite.png`: Full opaque hardware-composited LCD frame
- `bg1.png`: Screen 1 (BG1) layer only, transparent where disabled or color-0 transparent
- `bg2.png`: Screen 2 (BG2) layer only, honoring the BG2 window and color-0 transparency
- `oam.png`: Sprite (OAM) layer only, honoring the sprite window, 32-per-scanline limit, and color-0 transparency

Detects Mono 2bpp, Color 2bpp, Color 4bpp Planar, and Color 4bpp Packed automatically from port `0x60` and the RAM size. `-o` also accepts `--output` or `--out-dir`. Pass `--json` for structured metadata (`width`, `height`, `mode`, `bg1_enabled`, `bg2_enabled`, `oam_enabled`, `sprite_count`, `outputs`).

To capture `ram.bin` and `ports.bin` from Mesen2 at the current frame, run this Lua snippet in the Mesen2 Script Window:

```lua
local ram_size = emu.getMemorySize(emu.memType.wsWorkRam)
local ram = {}
for i = 0, ram_size - 1 do
  ram[i + 1] = string.char(emu.read(i, emu.memType.wsWorkRam))
end
local f_ram = assert(io.open("ram.bin", "wb"))
f_ram:write(table.concat(ram))
f_ram:close()

local ports = {}
for i = 0, 255 do
  ports[i + 1] = string.char(emu.read(i, emu.memType.wsPort))
end
local f_ports = assert(io.open("ports.bin", "wb"))
f_ports:write(table.concat(ports))
f_ports:close()
```

---

## Text and fonts

```sh
swankit extract text cartridge.wsc --def text.json --table dialog --json
swankit extract text cartridge.wsc --def text.json --table dialog --output text-dump.json
swankit extract font cartridge.wsc --def text.json --font main --columns 16 --output font.png
```

`--def` accepts a `swankit-text-def/1` JSON path or a bundled neutral ID. Named tables and fonts follow [text definitions](text-definitions.md).

- JSON text dumps retain offsets, raw and normalized text, consumed bytes, termination, page state, and exact source tokens. Plain output prints offset plus raw text.
- Font atlases render full glyph bitmaps in grayscale with transparent unused cells (advance widths do not crop bitmaps). `--columns` defaults to `16`.
- Extraction is capped at 65,536 strings and the text library's bounded input/output/token limits.

Example `swankit-text-def/1` definition for byte `0x41` followed by a zero terminator:

```json
{
  "schema": "swankit-text-def/1",
  "id": "example",
  "map": {
    "schema": "swankit-charmap/1",
    "entries": [{"bytes": "41", "text": "A"}],
    "controls": [{"code": 0, "ends": true}]
  },
  "tables": {
    "dialog": {"kind": "fixed", "offset": 0, "count": 1,
               "stride": 2, "length": 2, "require_end": true}
  },
  "fonts": {
    "main": {"offset": 16, "count": 1, "stride": 16,
             "format": "bpp2", "tiles_wide": 1, "tiles_high": 1}
  }
}
```

---

## Patches

```sh
swankit patch create original.dat edited.dat --output edit.ips
swankit patch create original.dat edited.dat --format bps --output edit.bps
swankit patch apply edit.bps original.dat --output patched.dat
swankit patch apply update.ips cartridge.ws --overlap last-write-wins \
  --growth zero-fill --output patched.ws --json
```

- **`patch create BASE TARGET --output PATCH [--format ips|bps] [--force] [--json]`**: Encodes a deterministic IPS or BPS (`BPS1`) patch from `BASE` to `TARGET`. When `--format` is omitted, selects `bps` if `--output` ends with `.bps` (case-insensitive) and defaults to `ips` otherwise.
- **`patch apply PATCH BASE --output FILE [--overlap reject|last-write-wins] [--growth reject|zero-fill] [--force] [--json]`**: Auto-detects `BPS1` or IPS from the patch bytes (UPS patches return an unsupported-format error) and caps output at 64 MiB.
  - **IPS**: Rejects overlapping records and output growth by default; pass `--overlap last-write-wins` and `--growth zero-fill` explicitly when patch policy requires them. Validates RLE runs, record extents, and optional EOF size extensions.
  - **BPS (`BPS1`)**: Validates source, target, and patch CRC-32 checksums and applies `SourceRead`, `TargetRead`, `SourceCopy`, and `TargetCopy` actions (`--overlap` and `--growth` apply only to IPS).

---

## Saves

The default `saves` feature enables save commands (building with `--no-default-features` omits save support and returns a feature error).

```sh
swankit save decode save-definition.json save.eeprom --json
swankit save decode auto save.eeprom --json
swankit save set save-definition.json save.eeprom --field 0 --value 7 --output edited.eeprom
swankit save fix save-definition.json damaged.eeprom --output repaired.eeprom --json
swankit detect save.eeprom --context context.json --json
```

Definitions are external `swankit-save-def/1` or `swankit-save-def/2` JSON files or bundled definition IDs. See [save definitions](save-definitions.md) for the full schema.

- **`save decode DEF SAVE [--context CTX] [--name NAME] [--json]`**: Returns the complete decoded JSON tree, including invalid and empty record flags. With `auto`, requires exactly one positive candidate and reports ambiguity otherwise.
- **`save set DEF SAVE --field INDEX --value JSON [--all-copies] [--no-repair] [--skip-validation] [--context CTX] [--name NAME] --output OUT [--force] [--json]`**:
  - Selects a stored field by zero-based index; `--value` is a JSON scalar or byte array matching the stored encoding.
  - Requires the unmodified input to hold a usable record before editing or repairing (no option bypasses this input check).
  - By default, repairs checksums/records and requires a usable post-repair record.
  - `--all-copies`: Applies the value to every member of a declared v2 copy group in one staged edit.
  - `--no-repair`: Disables checksum and record repair while keeping constraints and the post-edit usability check enabled.
  - `--skip-validation`: Bypasses v2 semantic constraints (unsigned range, enum, packed BCD) and the post-edit usability check while keeping storage bounds and byte representation checks (`"validation": "skipped"` in output). Works independently of `--no-repair`.
- **`save fix DEF SAVE [--context CTX] [--name NAME] --output OUT [--force] [--json]`**: Runs the definition's repair program and requires a usable post-repair record.

All save operations preserve image length and write only after success.

### External context (`--context` and `--name`)

Supply lookup tables and companion images explicitly via `--context`:

```json
{"schema":"swankit-save-context/1","tables":{"lookup":[0,1,2]},"images":{}}
```

`tables` and `images` default to empty objects of byte arrays; unknown fields, schema versions, and out-of-range bytes are errors. The library never reads host files implicitly for companions. `--name` overrides the logical input name (defaulting to the source path), preserving filename-keyed results when a staged file has a different name. `detect` accepts `--context` and (for a single input) `--name`.

---

## Codecs

```sh
swankit extract codec cartridge.wsc --def codec.json --output decoded.dat --json
```

A `swankit-codec-def/1` JSON file selects one codec stream and its bounds:

```json
{
  "schema": "swankit-codec-def/1",
  "codec": "lz-rle-7f",
  "offset": 4096,
  "length": 128,
  "max_output": 512
}
```

- `offset` defaults to `0`; `length` and `max_output` (at most 65,536 bytes) are required.
- Optional `history` supplies an array of known preceding bytes for grammars that accept it.
- All definitions reject unknown fields and schema versions. JSON metadata includes `consumed` (exact consumed stream bytes through the stopping point, excluding trailing carrier data).

### Supported codec selectors

| Codec | Summary and required parameters |
| --- | --- |
| `lz-rle-7f` | Flag-byte LZ/RLE stream; accepts optional `history`. |
| `lz-bits-16` | 16-bit flag-word LZ stream; accepts optional `history`. |
| `lz-u8-zero` | Literal blocks and backward matches terminated by a zero command (`consumed` includes the zero command). |
| `lz-word16-msb` | Starts at its mode byte (mode 0 = little-endian u16 literal count; nonzero = little-endian flag words consumed MSB-first, ending at zero match token). Refuses external `history`. |
| `lz-word-counted` | Nonzero little-endian command count, word-command table, and separate literal pool. `offset` anchors the 64 KiB source window; refuses missing history, window crossing, and output overflow. |
| `okumura-lzss` | Requires `decoded_size`; optional `bit_order` (`lsb-first` default or `msb-first`) and `fill` (default `0`). Uses ring fill and rejects external `history`. |
| `lzss-u16-zero` | Length-prefixed LZSS; accepts `destination` (default `8192`) and `prehistory` (`low5-prefix`, `low8-prefix`, or `zero-until-start`). |
| `lzss-12` | External-length LZSS; requires `decoded_size` and accepts explicit `history`. |
| `lzss-12-ext` | Supports decode and encode. Requires `decoded_size` (not `decoded_length`) and optional `history` (empty by default, no implicit zero prehistory). LSB-first flags (`0` = literal, `1` = match with optional length extension byte); final match clamps to `decoded_size`. Zero `decoded_size` consumes 0 bytes. |
| `flag16-distance11` | 16-bit flag word with 11-bit match distance. |
| `mask16-fill` | Supports decode and encode. Nonzero group-count byte specifies 16 outputs per group (fill byte + LE 16-bit mask, bits `0x80..0x01` low byte then high byte). Optional `decoded_size` must equal `16 * group_count`; refuses `history` and zero count. |
| `lz-command16-lsb` | Supports decode and encode. Big-endian u16 command count (not byte count); LSB-first flags (`0` = literal, `10` = literal run of `len + 11`, `11` = LE backreference with 12-bit `distance - 1` and 4-bit length code). Requires known `history` for pre-output matches; optional `decoded_size` checks final length. |
| `lzss-msb-distance12` | Supports decode and encode. Requires `decoded_size`; set `offset` to first flag byte. MSB-first flags (`0` = literal, `1` = 2-byte LE match with upper 12 bits `distance - 1` and low 4 bits `length - 3`). Accepts explicit `history`; zero `decoded_size` consumes 0 bytes. |
| `lzss-be-units` | Explicit unit-count token extraction (decode only). See details below. |

### `lzss-be-units` (explicit unit-count extraction)

`lzss-be-units` uses a positive big-endian unit count and LSB-first flags (`1` = literal), converting packed distance/length fields into `lzss-12` before decoding.

```json
{
  "schema": "swankit-codec-def/1",
  "codec": "lzss-be-units",
  "offset": 0,
  "length": 4096,
  "max_output": 65536,
  "unit_size": 16,
  "source_width": 16,
  "original_sha256": "REPLACE_WITH_64_HEXADECIMAL_DIGITS"
}
```

- `length` is the bounded input cap. `unit_size` and `source_width` are required and accept only `16` or `32`.
- `original_sha256` identifies the complete original input and is verified before output creation. Optional `decoded_size` must match the header; `history` must be empty.
- Header-derived length must fit `max_output` and 65,536 bytes (`source_width: 16` also refuses lengths above 65,535). Zero header, zero distance, pre-output references, truncated input, and out-of-bounds matches are refused.
- JSON output keeps `details.consumed` and adds `details.provenance` (`swankit-codec-extraction/1`), recording original/normalized consumption and SHA-256 digests. Refusals use the same schema with `status: "refused"`, a stable `reason`, and `error`.

---

## Sound

### Auto-detected ROM soundtrack listing and WAV rendering (33 drivers)

```sh
swankit sound list --rom cartridge.ws --json
swankit sound render --rom cartridge.ws --track 0 --seconds 30 \
  --fade-seconds 2 --channels 0,1,2,3 --out-wav track0.wav --json
swankit sound render-all --rom cartridge.ws --out-dir soundtrack \
  --seconds 30 --fade-seconds 2 --json
```

- **`sound list --rom ROM [--json]`**: Probes the ROM across all 33 built-in WonderSwan sound drivers (covering PSG wavetables, LFSR noise, Channel 2 voice/DMA, and DPCM/PCM streamers) and reports the detected driver ID, label, segment offset, and discovered BGM/SFX tracks.
- **`sound render --rom ROM --track N --out-wav WAV [OPTIONS]`**: Synthesizes a single track to 24 kHz 16-bit stereo PCM WAV.
  - `--seconds S`: Render duration clamped to `1.0..=180.0` (default `30.0`).
  - `--fade-seconds F`: Fade-out tail (`0` to disable; previews `>= 10s` automatically apply a `2.0s` fade-out when reaching `--seconds`). Renders also apply a first-order DC-blocking high-pass filter (`R = 0.996`) per stereo channel.
  - `--channels LIST`: Comma-separated hardware PSG channels to enable (`0` = Ch1, `1` = Ch2 / Voice DMA, `2` = Ch3 / Sweep, `3` = Ch4 / LFSR Noise).
  - `--json`: Reports both requested `seconds` and actual `rendered_seconds`.
- **`sound render-all --rom ROM --out-dir DIR [OPTIONS]`**: Detects the driver once and batch-renders every discovered track as `.wav` files (`001_bgm_01.wav`, etc.). Accepts `--seconds`, `--fade-seconds`, `--channels`, `--force`, and `--json`. Never overwrites existing files without `--force`.

### SDK and cell sound driver simulation

```sh
swankit sound sdk-discover --rom cartridge.ws --out-json link.json --json
swankit sound sdk-render --rom cartridge.ws --auto-link --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
swankit sound sdk-render --rom cartridge.ws --link link.json --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
swankit sound cell-render --rom cartridge.ws --link cell-link.json --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
```

- **`sound sdk-discover`**: Scans a ROM for a linked standard SDK two-byte-cell sound driver (including jump-table extended and inline-sweep variants) and writes a link configuration JSON file usable by `sdk-render --link`.
- **`sound sdk-render`**: Steps the tick-level SDK two-byte-cell driver using `--auto-link` or caller-supplied addresses from `--link` (`segment_file_offset`, `link`, optional `headphones`, `tracks_per_song`, `cycles_per_tick`, `song_count`, `songs`). Supports tone/noise channels, banked/chained Channel 2 PCM voice notes, and Channel 3 hardware sweep readback. Bounded at 100,000 ticks. Optional `--tracks N` (`1..=8`) overrides tracks per song, and `--initial-phase N` (`0..=255`) sets the initial vibrato phase counter.
- **`sound cell-render`**: Steps the tick-level four-byte-cell ADSR driver using caller-supplied linked addresses from `--link` (`link`, optional `cycles_per_tick`), with eight music/SFX slots, four-stage ADSR envelopes, 16x16 volume curve, waveform reloads, channel-4 noise control, and SFX masking/restoration.

Output flags:
- `--out-json`: Writes a `swankit-sdk-sound/1` or `swankit-cell-sound/1` summary.
- `--out-events`: Writes per-write register events (`.json` array or tab-separated `tick\tcycle\tkind\ttarget\tvalue`).
- `--out-wav`: Renders 24 kHz stereo PCM with `--reload-mode next-period` (default) or `immediate`.

### Definition-driven sound extraction (`extract sound`)

```sh
swankit extract sound cartridge.wsc --def sound.json --json
swankit extract sound cartridge.wsc --def sound.json --output sound-dump.json
```

A `swankit-sound-def/1` definition selects `wave`, `unsigned-pcm`, `sdk-sequence`, `cell-sequence`, or `byte-sequence` over a bounded extent:

```json
{"schema":"swankit-sound-def/1","format":"sdk-sequence","offset":8192,"length":256}
```

- `wave`: Returns arrays of 32 four-bit samples (`0..15`, low nibble first) per complete 16-byte wave.
- `unsigned-pcm`: Requires an explicit positive `sample_rate` and exact byte `length`; returns signed 16-bit values `(n - 128) * 256` in JSON (use Python's `Pcm.s16le()` for raw PCM bytes).
- `sdk-sequence`, `cell-sequence`, `byte-sequence`: Returns structured decoded records, offsets, and consumed extents, stopping at the first terminator (does not execute calls, loops, bank changes, or mode transitions). `byte-sequence` also accepts `dialect` (`a`, `b`, or `c`, default `a`), `direct`, `direct_divisor`, `channel`, and `call_depth_bytes`.

---

## Common format search

```sh
swankit assets search cartridge.wsc --output leads.json [--config cfg.json] [--json]
swankit assets search-corpus manifest.json --output results_dir --jobs 8 [--resume] [--json]
```

Runs read-only heuristic and bounded codec/layout searches to produce ranked leads (not verified asset maps). See [format search](format-search.md) for options, capture/reader patterns, resource budgets, and resume identity checks.

---

## Advanced and plumbing

### Serial link relay (`link`)

On Unix, `swankit link` relays binary serial byte streams across TCP, `stdio`, shell helpers, raw serial devices (Linux), or the WonderGate core. Its `stdout` is raw bytes when using `stdio`, and its TSV log requires a new file. See [link endpoints and recipes](link.md).

### WonderGate server

```sh
swankit wg-server --data DATA_DIR --wire WIRE_DIR --bind 127.0.0.1 \
  --http-port 8080 --bpl-port 5555
swankit wg-server --data TEST_DATA --wire TEST_WIRE \
  --clock fixed:20261005200403 --seed 123
```

- `--data` and `--wire` (alias `--logs`) are required. Bind address defaults to loopback (`127.0.0.1`); ports default to `80` / `5555` (`0` selects an ephemeral port and prints both actual addresses at startup).
- Clock defaults to system UTC (`fixed:YYYYMMDDHHMMSS` is UTC, with `gettime` converted to JST). Entropy comes from the OS; an unsigned 64-bit decimal `--seed` enables deterministic test tokens.
- Journal records append to `DATA_DIR/journal.jsonl` (fsynced before success) and lossless transactions append to `WIRE_DIR/wire.jsonl` with raw byte sidecars (fsynced before closing HTTP or reading the next BPL message).
- Serves bundled shared services and validated title definitions (phase sync, check-in acknowledgments, rankings, static stock, and explicit `501` content refusals). See [WonderGate title definitions](wondergate-title-definitions.md) and [ws-wondergate-server](../crates/ws-wondergate-server/README.md).

### WonderGate raw executables (`wg-adapter` and `wg-decode`)

`swankit wg-adapter` and `swankit wg-decode` share their implementations with the standalone `wg-adapter` and `wg-decode` binaries for Mednafen `excomm` use and serial tap inspection. See [WonderGate raw mode](wondergate.md#raw-executables).

### Experimental Java interop (`interop`)

`swankit interop --json [--server]` exposes a versioned JSON-lines protocol for Java evaluation. Recoverable request errors appear in replies on `stdout` without failing the process. See the [interop contract](../crates/swankit-ffi/README.md).

### Offline distributions and contributor verification

- Offline release packets include this reference, schemas, and crate guides; see [offline distribution](distribution.md) for installation and platform requirements.
- For CI verification and external corpus staging (`tools/stage-corpus.py`), see [CONTRIBUTING.md](../CONTRIBUTING.md).
