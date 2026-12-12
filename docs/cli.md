# Command line

`wg-adapter` and `wg-decode` also build as stand-alone binaries for emulator
excomm use and tap inspection. The matching `swankit wg-adapter` and
`swankit wg-decode` commands share their implementations. See
[WonderGate raw mode](wondergate.md#raw-executables) for arguments, environment
configuration, EOF behavior and the lossless byte log.

Download the CLI from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases)
or build it with `cargo build -p swankit-cli --locked`. See the [wiki CLI examples](https://jidoughost-tl.github.io/wonderswan-wiki/guides/swankit-examples) for end-to-end walkthroughs. The
examples assume the resulting `swankit` is on PATH. Use `--help` for syntax,
`--version` (or `-V`) to print the package version, `--version --json` to emit
the `formatkit.build-identity.v1` JSON contract, and `capabilities [--json]` to
list supported formats (`formatkit.capabilities.v1`).
Hardware interpretation comes from the owner crates and
[hardware sources](hardware.md); extraction definitions supply offsets and
formats, never game detection from a filename.

On Unix, `swankit link` relays binary serial streams. See [link endpoints and recipes](link.md).
Its stdout is raw bytes when using `stdio`, and its TSV log requires a new file.

`--json` prints machine results on stdout. Errors are one JSON object with an
`error` string on stderr and exit status 1; plain mode prints readable errors.
Detection of unknown or ambiguous bytes is a successful inspection, represented
by `selected: null` and a candidate list. A file read error aborts the command.
Binary artifacts require `--output`; text and sound can write JSON to
`--output` or display on stdout. Existing outputs require `--force`; use a
separate destination to preserve the source. Paths and command arguments must
be UTF-8; use `--` before positional paths beginning with `--`. Numeric options
accept decimal or `0x` hexadecimal. JSON numbers are decimal.

## Cartridge facts and detection

The experimental `interop --json [--server]` command is a separate versioned
JSON-lines protocol for Java evaluation. Request errors appear in replies on
stdout, and a recoverable request error does not fail the process. See the
[interop contract](../crates/swankit-ffi/README.md) for framing, operations,
buffer limits and child lifecycle requirements.

```sh
swankit info cartridge.wsc
swankit info cartridge.wsc --json
swankit checksum cartridge.wsc --json
swankit checksum cartridge.wsc --fix --output fixed.wsc --json
swankit detect cartridge.ws save.eeprom update.ips --json
```

`info` requires the composed ws-rom probe, then reports footer fields, publisher,
reset address, orientation, bus width, ROM cycles, save declaration, actual and
declared sizes and checksum status. Checksum and declared-size mismatches remain
visible facts. The JSON contains numeric codes rather than presentation hex.

`checksum` verifies the 16-bit WonderSwan footer checksum (sum of all bytes
preceding the final two bytes modulo 65,536). With `--fix`, it writes the
recomputed checksum to `--output ROM` (or in place with `--force`).

`detect` classifies by owner content probes. ROM and IPS checks do not trust
extensions. Headerless codecs, tiles, text and driver sequences have no global
probe and need a selected definition. Candidate lists and confidence labels are retained to expose
ambiguity. Save media interpretations and semantic definition candidates are
reported separately; a size match alone cannot authorize an automatic edit. Individual file reads are capped at 64 MiB and definitions at 4 MiB.

## Tiles and snapshots

```sh
swankit tiles cartridge.wsc --offset 0x1000 --length 0x400 \
  --format 2bpp --columns 16 --scale 2 --output tiles.png
swankit tiles display.snapshot --snapshot --color --output screen.png
swankit tiles display.snapshot --snapshot --profile java --output diagnostic.png
```

Atlas formats are `2bpp`, `4bpp-planar` and `4bpp-packed`; offset and length
select complete source tiles. `--length` and `--format` are required. Columns
default to 16 and scale to 1. Atlases use an explicit diagnostic grayscale
palette (index zero white), not a guessed ROM palette.

A snapshot is exactly 65,536 RAM bytes followed by 256 port bytes. `--color`
selects color hardware; absence selects monochrome. The default `hardware`
profile and optional `java` diagnostic profile preserve ws-gfx's documented
policy differences. Snapshot rendering uses the actual palette in the snapshot.
RGBA allocations are capped at 64 MiB. The CLI's small PNG writer emits RGBA8,
filter zero, noninterlaced images with stored DEFLATE blocks according to the
[PNG specification](https://www.w3.org/TR/png-3/); it favors simple, valid output
rather than compressed file size. No PNG dependency enters the product library.

## PPU layer split

```sh
swankit ppu split --ram ram.bin --ports ports.bin -o out_dir [--force] [--json]
```

Splits a live WonderSwan Work RAM dump (`>= 16 KiB` for Mono or `64 KiB` for
Color) and a `256`-byte I/O port dump into four `224x144` RGBA PNGs inside
`out_dir`:

- `composite.png`: full opaque hardware-composited LCD frame
- `bg1.png`: Screen 1 (BG1) layer only, transparent where disabled or color-0 transparent
- `bg2.png`: Screen 2 (BG2) layer only, honoring the BG2 window and color-0 transparency
- `oam.png`: Sprite (OAM) layer only, honoring the sprite window, 32-per-scanline limit, and color-0 transparency

Supports Mono 2bpp, Color 2bpp, Color 4bpp Planar, and Color 4bpp Packed modes
automatically from port `0x60` and the RAM buffer size. `-o` also accepts
`--output` or `--out-dir`; pass `--force` to overwrite existing PNGs and
`--json` for structured metadata (`width`, `height`, `mode`, `bg1_enabled`,
`bg2_enabled`, `oam_enabled`, `sprite_count`, `outputs`).

To capture `ram.bin` and `ports.bin` from Mesen2 at the current frame, run this
Lua snippet in the Mesen2 Script Window:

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

## Text and fonts

```sh
swankit extract text cartridge.wsc --def text.json --table dialog --json
swankit extract text cartridge.wsc --def text.json --table dialog --output text-dump.json
swankit extract font cartridge.wsc --def text.json --font main --columns 16 --output font.png
```

`--def` accepts a `swankit-text-def/1` JSON path or one of ws-text's neutral
bundled IDs. Named tables and fonts follow [text definitions](text-definitions.md).
The JSON text dump retains offsets, raw and normalized text, consumed bytes,
termination, page state and exact source tokens. Plain output is offset plus
raw text. Font atlases use full glyph bitmaps, grayscale and transparent unused
cells; definition advance widths do not crop bitmaps. Columns default to 16.
Text extraction limits are ws-text's bounded default input, output and token
limits and a maximum of 65,536 strings.

A synthetic definition for the byte `41` followed by a zero terminator:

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

## Mapped assets

Replacement needs a ROM of at least 64 KiB (65,536 bytes); smaller mapped
buffers can verify and extract. It rewrites the final two bytes with the
little-endian sum of all preceding bytes modulo 65,536. It does not validate every footer
field or require a correct input checksum.

```sh
swankit map verify cartridge.wsc assets.json --json
swankit map markdown assets.json
swankit assets export cartridge.wsc --asset-map assets.json -o extracted [--upright]
swankit assets verify cartridge.wsc assets.json --json
swankit assets extract cartridge.wsc assets.json extracted [--upright]
swankit assets strings cartridge.wsc assets.json --id message \
  --output message.strings.json [--force] [--json]
swankit assets tile-usage cartridge.wsc assets.json --id bg_map [--upright] [--json]
swankit assets replace cartridge.wsc assets.json --id message \
  --from extracted/message.txt --text-framing lf \
  -o edited.wsc --map-out edited-assets.json
swankit assets replace-batch cartridge.wsc assets.json --spec edits.json \
  -o edited.wsc --map-out edited-assets.json [--upright] [--allow-overlap] [--json]
```

All `map` and `assets` commands accept both `formatkit.asset-map.v1` and
`swankit-asset-map/1` documents. `map verify` checks ROM identity (`rom_sha256`
and `total_bytes`), per-entry slice bounds and `sha256` when present, and
test-decodes every `mapped` entry, reporting mapped bytes and ROM coverage.
`map markdown` prints a Markdown summary table of the map's entries.
`assets export ROM --asset-map MAP -o DIR` exports all mapped assets to `DIR`
with the same output safety and `--force` / `--json` semantics as `assets extract`.

`assets strings ROM MAP --id ID [--output FILE.strings.json] [--force] [--json]`
splits a NUL-delimited (`0x00`) text asset into indexed `swankit.strings/1`
records (`index`, `offset`, `rom_offset` when uncompressed, `max_bytes`,
`nul_count`, `orig`, `text`) using the asset's configured text decoder
(`shift-jis`, `ascii`, `charmap`, or `script-sjis`). Omit `--output` to print
the JSON document to stdout, or pass `--output FILE.strings.json` (with optional
`--json` for a concise receipt).

Passing a `.strings.json` file (or any JSON document with
`"schema": "swankit.strings/1"`) to `assets replace --from` or
`assets replace-batch` applies record-level patching against the original
decoded payload. Partial `records` lists are matched by `index` and leave
untouched records bit-for-bit identical:

- `"mode": "in-place"` (default): hard-fails with `index`, `encoded_bytes`, and
  `max_bytes` if any edited record overflows its slot; auto-pads shorter records
  with `"pad": "nul"` (`0x00`, default) or `"space"` (`0x20`, overrideable per
  record) so every `<0x00>` record offset stays invariant.
- `"mode": "sequential"`: reassembles all records back-to-back with their
  original NUL separators (no per-record `max_bytes` cap) and delegates placement
  and whole-asset relocation into `free_space` (when `references_complete: true`)
  to the standard replacement pipeline.
- `"mode": "repack"`: packs variable-length records back-to-back with single NUL
  terminators, delegates placement/relocation, and optionally rewrites a declared
  `pointer_table` (`{"offset", "width", "endian", "base"}`) with each record's
  final offset relative to the placed bank base.

`assets tile-usage` audits how many tilemap cells reference each tile index,
separating shared tiles (`count > 1`) from unique tiles (`count == 1`). It
accepts `--id` (or alias `--tilemap`) and `--upright` (which rotates reported
`(col, row)` cell coordinates 90 degrees CCW on vertical ROMs to match
`--upright` extracted PNGs).

`assets replace-batch` applies asset replacements and optional code mods in one
atomic pass and recomputes the ROM footer checksum once. `--spec` points to a
JSON file in either array form (`[{"id": "ASSET_ID", "input": "file.png"}]`) or
wrapped form:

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

`"from"` is accepted as an alias for `"input"`, `"patches"` is accepted as an
alias for `"code_mods"`, and each replacement entry may also set optional
`"upright"` (bool) and `"text_framing"` (`"lf"`). Raw byte hunks accept
`"offset"` as a hex string (`"0x..."`) or integer, `"bytes"` and optional
`"expected"` as hex strings (with optional spaces) or byte arrays, and reject
the build if `"expected"` does not match the ROM bytes at `"offset"`. Patch
entries accept `.ips` or `.bps` (`BPS1`) files. Code mods and replacements run
in deterministic order (`"code-mods-first"` by default, or
`"replacements-first"`), and any byte-range collision between a code mod and a
queued asset replacement fails cleanly unless `--allow-overlap` (or
`"allow_overlap": true`) is set. JSON output includes both `code_mods_applied`
and `replacements`. Passing `--upright` rotates rendered tile, font, sprite,
tilemap, and screen PNGs 90 degrees CCW on extract and 90 degrees CW on replace
when the ROM header declares vertical orientation (a no-op on horizontal ROMs).

Each mapped text `.txt` is one decoded string plus one framing LF, including
empty strings and strings containing CR or LF. Default `.txt` replacement
removes one optional final LF and then one optional CR, even without an LF.
This preserves legacy CRLF handling but can drop a content CR. The explicit
`--text-framing lf` mode removes only one optional final LF and preserves all
remaining CR and LF characters; without a final LF, it keeps the whole string.
Retain the framing LF when editing, including after a content LF or CRLF.
Other values and uses outside `.txt` text replacement are refused before writes.

PNG supplies supported image edits. Files with other extensions, such as
`.bin`, supply decoded payload bytes directly, including encoded character and
control bytes and terminators; they must omit `--text-framing`. Renaming a text
export is not a conversion to those bytes. Compressed assets are re-encoded by
their codec. Keep the output ROM with its returned map. See [asset maps and
replacement](asset-maps.md) for text framing examples, code unit tables,
allocation, relocation, layout limits and output safety.

## Codec extraction

```sh
swankit extract codec cartridge.wsc --def codec.json --output decoded.dat --json
```

A `swankit-codec-def/1` definition explicitly selects one codec stream. For example:

```json
{"schema":"swankit-codec-def/1","codec":"lz-rle-7f",
 "offset":4096,"length":128,"max_output":512}
```

`codec` is `lz-rle-7f`, `lz-bits-16`, `lz-u8-zero`, `lz-word16-msb`, `lz-word-counted`, `okumura-lzss`, `lzss-u16-zero`,
`lzss-12`, `lzss-12-ext`, `flag16-distance11`, `mask16-fill`,
`lz-command16-lsb` or `lzss-msb-distance12`. `lz-u8-zero` uses literal blocks and backward matches terminated
by a zero command; its consumed length includes that command and excludes any
following carrier bytes. The length-prefixed grammar accepts `destination` (default 8192)
and `prehistory` (`low5-prefix`, `low8-prefix`, `zero-until-start`). The
external-length grammar requires `decoded_size` and accepts explicit `history`. `offset` defaults to
zero; `length` and `max_output` are required. The output bound is at most
65,536 bytes. Optional `history` is an array of known preceding bytes for
grammars that accept it. The library reports consumed stream bytes through
the grammar’s stopping point; trailing carrier data remains available. A
counted grammar stops when its declared count is exhausted. JSON artifact
metadata includes `consumed`.

`lz-word16-msb` starts at its mode byte. Mode zero reads a little-endian u16
literal count and those bytes. A nonzero mode uses little-endian flag words,
consumed most-significant bit first with refill only before the next command.
It refuses external history. Its extent ends after the counted payload or
zero match token; any carrier prefix belongs outside the definition's offset.

Okumura requires `decoded_size`; optional `bit_order` is `lsb-first` (default)
or `msb-first`, and `fill` defaults to zero. It uses ring fill and rejects an
external `history`. All definitions reject unknown fields and schema versions.

`lzss-12-ext` supports both decoding and encoding. It requires `decoded_size` and accepts `history`
as explicitly known preceding bytes (empty by default), with no implicit zero
prehistory. Its least-significant-first flags select literals with zero and
matches with one; match lengths can include an extension byte. A final match
clamps to the requested output size after consuming its complete token. A zero
`decoded_size` returns empty output and consumes zero bytes; it does not infer
a carrier header convention. `consumed` excludes unused carrier bytes.
The standalone field is `decoded_size`; `decoded_length` is not an alias.

`mask16-fill` supports both decoding and encoding. Its nonzero group-count byte specifies
sixteen outputs per group. Each group carries a fill byte and a little-endian
16-bit mask; bits run `0x80` through `0x01` in the low byte, then the high byte.
A set bit emits the group fill byte and a clear bit consumes a literal. Optional
`decoded_size` must equal sixteen times the group count; `history` is rejected.
The zero count is refused because the source loop wraps to 65,536 iterations,
not because it represents empty output.

`lz-command16-lsb` supports both decoding and encoding. Its big-endian 16-bit count is the number of
commands, not output bytes. A zero count consumes only that two-byte count and
returns empty output. Lazy least-significant-first flag bits select one
literal (`0`), a literal run (`10`, with one length byte plus eleven), or a
backreference (`11`). The little-endian token stores distance minus one in its
low twelve bits and a length code in its high four bits: nonzero codes add two;
zero reads an extension byte and adds eighteen. Copies may overlap. The
decoder reports its exact consumed extent and requires known history when a
backreference reaches before produced output. Optional `decoded_size` checks
the final result length.

`lzss-msb-distance12` supports both decoding and encoding and requires `decoded_size`. Set `offset`
to the first flag byte. Its MSB-first flag bytes select a literal with zero
and a two-byte little-endian match with one. The upper twelve bits store
distance minus one and the low four bits store length minus three. A match
can overlap and the final match is clipped after reading its entire token.
Explicit `history` supplies known preceding bytes. A zero `decoded_size`
consumes zero bytes.

## Sound extraction

```sh
swankit extract sound cartridge.wsc --def sound.json --json
swankit extract sound cartridge.wsc --def sound.json --output sound-dump.json
```

A `swankit-sound-def/1` definition selects `wave`, `unsigned-pcm`,
`sdk-sequence`, `cell-sequence` or `byte-sequence` and a bounded extent:

```json
{"schema":"swankit-sound-def/1","format":"sdk-sequence",
 "offset":8192,"length":256}
```

Wave extraction returns arrays of 32 four-bit samples per complete 16-byte
wave. Unsigned PCM requires an explicit positive `sample_rate` in the definition
and returns signed sample values at that source rate, without a WAV wrapper. Sequence extraction returns structured decoded
records, offsets and consumed extents, stopping at the first terminator.
It does not execute calls, loops, bank changes or driver mode transitions.
A missing terminator, truncated record or unsupported opcode is an error.
Sequence work is capped at the owner's record limit.

Byte sequences additionally accept `dialect` (`a`, `b` or `c`, default `a`),
`direct`, `direct_divisor`, `channel` and `call_depth_bytes` (all default zero
or false). Those fields are the explicit input mode for the owner instruction
parser. Definitions reject unknown fields and schema versions.

For a packed wave at the beginning of a caller-owned file, a minimal sound
definition is:

```json
{"schema":"swankit-sound-def/1","format":"wave","offset":0,"length":16}
```

`extract sound` returns 32 values in 0..15 per wave, low nibble first. For
unsigned PCM, select `"format":"unsigned-pcm"`, set the exact byte `length`
and a positive `sample_rate`; samples become signed 16-bit values using
`(n - 128) * 256`. The rate is supplied by the caller, not detected from bytes.
These operations export JSON; Python's `Pcm.s16le()` supplies raw PCM bytes.

### Auto-detected ROM sound listing and WAV rendering (33 drivers)

```sh
swankit sound list --rom cartridge.ws --json
swankit sound render --rom cartridge.ws --track 0 --seconds 30 \
  --fade-seconds 2 --channels 0,1,2,3 --out-wav track0.wav --json
swankit sound render-all --rom cartridge.ws --out-dir soundtrack \
  --seconds 30 --fade-seconds 2 --json
```

`sound list` probes the ROM across all 33 built-in WonderSwan sound drivers (covering PSG wavetables, LFSR noise, Channel 2 voice/DMA, and DPCM/PCM streamers) and reports the detected driver ID, label, segment offset, and discovered BGM/SFX tracks.

`sound render` synthesizes a single discovered track (`--track N`) to 24 kHz 16-bit stereo PCM WAV (`--out-wav WAV`), clamping `--seconds` to `1.0..=180.0` (default `30.0`). Preview renders apply a first-order DC-blocking high-pass filter (`R = 0.996`) per stereo channel to remove the WonderSwan PSG's unipolar positive DC bias, and automatically apply a `2.0s` smooth fade-out when a long preview (`>= 10s`) reaches `--seconds`. Use `--fade-seconds F` (`0` to disable) to set an explicit fade-out tail, and `--channels 0,1,2,3` to mute or solo individual hardware PSG channels (0 = Ch1, 1 = Ch2 / Voice DMA, 2 = Ch3 / Sweep, 3 = Ch4 / LFSR Noise). In `--json` mode, output includes both the requested `seconds` cap and the actual `rendered_seconds` derived from the WAV frame count.

`sound render-all` detects the ROM's sound driver once and batch-renders every discovered track into `--out-dir DIR` as cleanly named `.wav` files (`001_bgm_01.wav`, etc.), accepting `--seconds`, `--fade-seconds`, `--channels`, `--force`, and `--json` for structured batch summary output. Existing files in `--out-dir` are never overwritten unless `--force` is passed.

### SDK and cell sound driver simulation and rendering

```sh
swankit sound sdk-discover --rom cartridge.ws --out-json link.json --json
swankit sound sdk-render --rom cartridge.ws --auto-link --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
swankit sound sdk-render --rom cartridge.ws --link link.json --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
swankit sound cell-render --rom cartridge.ws --link cell-link.json --song 1 --ticks 4800 \
  --out-json meta.json --out-wav song.wav --out-events events.tsv --reload-mode next-period
```

`sound sdk-discover` scans ROM bytes for a linked standard SDK two-byte-cell sound driver (`ws_sound::drivers::sdk_discover::discover_sdk_link`, including jump-table extended and inline-sweep variants) and writes a `SdkLinkConfig` JSON document usable by `sdk-render --link`.

`sound sdk-render` drives the tick-level SDK two-byte-cell sound model (`ws_sound::drivers::sdk_driver::SdkDriver`) using either `--auto-link` or caller-supplied linked addresses from `--link` (`segment_file_offset`, `link`, optional `headphones`, `tracks_per_song`, `cycles_per_tick`, `song_count`, `songs`). It supports tone/noise channels, banked/chained Channel 2 PCM voice notes, and Channel 3 hardware sweep readback. It resets the driver, starts the selected song's tracks, and steps `--ticks` ticks (bounded at 100,000 ticks; WAV rendering also enforces `ws_sound::render::MAX_FRAMES`).

`sound cell-render` drives the tick-level four-byte-cell ADSR sound model (`ws_sound::drivers::cell_driver::CellDriver`) using caller-supplied linked addresses from `--link` (`link`, optional `cycles_per_tick`), with eight music/SFX slots, four-stage ADSR envelopes, 16x16 volume curve, waveform reloads, channel-4 noise control, and SFX masking/restoration.

Outputs are computed in memory before writing so any invalid ROM, missing link field, out-of-range song index, unsupported effect, or pre-existing destination without `--force` exits non-zero with zero partial outputs. `--out-json` writes a `swankit-sdk-sound/1` or `swankit-cell-sound/1` summary; optional `--out-events` writes per-write register events (`.json` array or tab-separated `tick\tcycle\tkind\ttarget\tvalue`); optional `--out-wav` renders 24 kHz stereo PCM via `ws_sound::render::render_cycles` with `--reload-mode next-period` (default) or `immediate`. For `sdk-render`, optional `--tracks N` overrides the track count per song (1..=8), and `--initial-phase N` (0..=255) sets the initial vibrato phase counter.

## IPS patches

```sh
swankit patch create original.dat edited.dat --output edit.ips
swankit patch apply edit.ips original.dat --output patched.dat
swankit patch apply update.ips cartridge.ws --overlap last-write-wins \
  --growth zero-fill --output patched.ws --json
```

Default application rejects overlaps and growth. Select last-write-wins and
zero-fill explicitly when independently reviewed patch policy requires them.
The owner parser checks RLE, record extents and optional EOF size extensions;
output is capped at 64 MiB. Creation uses the existing deterministic ws-patch
encoder. Truncation and size extensions follow the owner's documented policy.

## Save commands

The default `saves` feature includes both save owner crates. Build the binary
with `--no-default-features` to omit save operations; requests then return a
clear feature error. Detection reports possible media by size and matching
bundled definition IDs with validity evidence. Size alone does not establish a
physical medium or title. Definitions share sizes and signatures, so `auto`
requires exactly one positive candidate and reports ambiguity otherwise.

```sh
swankit save decode save-definition.json save.eeprom --json
swankit save decode auto save.eeprom --json
swankit save set save-definition.json save.eeprom --field 0 --value 7 --output edited.eeprom
swankit save fix save-definition.json damaged.eeprom --output repaired.eeprom --json
swankit detect save.eeprom --context context.json --json
```

Definitions are external `swankit-save-def/1` or `/2` JSON files or bundled IDs read
from those definitions. Decode returns the owner's complete JSON tree, including
invalid and empty record flags. It does not invent a successful semantic state
from a parse. See [save definitions](save-definitions.md) for the full schema.

`set` selects a stored field by its zero-based index; `--value` is a JSON scalar
or byte array matching the stored encoding. Version 2 definitions may add an
unsigned range, numeric enum or packed BCD constraint. `--all-copies` applies
the value to every explicitly named member of its copy group in one staged edit.
`set` first requires the unmodified input to hold a usable record under the
selected definition, using the same validity program as detection; otherwise it
refuses before editing or repairing and names the reason. No option bypasses
this input check. By default, `set` then repairs the candidate and requires a
usable post-repair record according to the definition's program and excluded
working regions.
`--no-repair` disables checksum and record repair while keeping validation and
the usability check enabled. `--skip-validation` explicitly bypasses semantic
constraints and the post-edit usability check while keeping storage bounds and
byte representation checks; the output report says `"validation":"skipped"`.
These two options work independently. `fix` invokes the owner's repair and
requires a usable post-repair record. All operations preserve image length and
write only after success.
Some definitions have no meaningful protection rewrite; their owner repair
rules apply. Fixed-field edits do not interpret arbitrary semantic encodings
or choose another image for an internal/companion field. Select the appropriate
image and field using the definition metadata. JSON artifact details include
the definition ID and all returned verification flags; invalid empty redundant
records may coexist with a usable stored record.

Optional `--context` explicitly supplies lookup tables and companion images:

```json
{"schema":"swankit-save-context/1","tables":{"lookup":[0,1,2]},"images":{}}
```

`tables` and `images` default to empty objects of byte arrays; unknown fields,
schema versions and out-of-range bytes are errors. Image keys are the exact
logical names requested by the definition program. The library reads no host
files for companions. `--name` overrides the logical input name (by default the
provided source path), preserving filename-keyed results and companion naming
when a staged input has a different filename. Detection accepts `--context`
and, for one input only, `--name` too. Auto selection uses those same explicit
inputs and ignores candidate parse errors; an execution error from a selected
definition is reported directly.

## Verification

`tools/ci.sh` runs synthetic CLI smoke tests and the independent PNG check.
Product corpus enrollment reuses the existing frozen owner facts and hashes,
verifies source hashes first and creates a new selection without changing them:

```sh
python3 tools/stage-corpus.py --product-detection --output "$STAGING_DIR"
python3 tools/stage-corpus.py --product-saves --output "$STAGING_DIR"
FORMATKIT_CORPUS_DIR="$STAGING_DIR" tools/ci.sh --corpus
```

Product and binary corpus handlers compare detections and ROM facts with those
external expectations through Formatkit's serialized safe runner. Corpus data,
population counts and golden hashes remain outside Git.

## WonderGate server

```sh
swankit wg-server --data DATA_DIR --wire WIRE_DIR --bind 127.0.0.1 \
  --http-port 8080 --bpl-port 5555
swankit wg-server --data TEST_DATA --wire TEST_WIRE \
  --clock fixed:20261005200403 --seed 123
```

`--data` and `--wire` are required; `--logs` is an alias for `--wire`.
The numeric bind address defaults to loopback and ports default to 80/5555.
Port zero requests an ephemeral port; startup prints both actual addresses.
The clock defaults to system UTC; fixed-clock digits are UTC, with gettime
converted to JST. Entropy comes from the operating system on Unix and Windows. An unsigned 64-bit
decimal seed opts into deterministic test tokens. Records append to `DATA_DIR/journal.jsonl`, and
lossless transactions append to `WIRE_DIR/wire.jsonl` with raw byte sidecars.
Terminate the owned process with the normal operating-system signal. Each
journal record is fsynced before service success. Completed wire entries are
fsynced before the HTTP connection closes or the next BPL message is read.
The command loads bundled shared services and validated title definitions.
Phase synchronization, empty check-in acknowledgments, newly submitted rankings,
static stock and explicit 501 content refusals are data-driven. `--data` stores
the journal; it does not select definition files. Edit shipped JSON and rebuild
to change CLI policy, or use `Server::from_definitions` in an embedding application.
See [the definition read/write guide](wondergate-title-definitions.md) and
[the server API](../crates/ws-wondergate-server/README.md).

## Trace-driven draft discovery

`swankit assets discover ROM EVIDENCE -o MAP --report REPORT` consumes normalized
`swankit-discovery-evidence/1` data. `--force` permits output replacement; `--json`
prints the coverage report. `swankit assets discover --help` lists the arguments.
`tools/discover-assets.py` prepares snapshots, runtime source groups, decompile
references and explicitly selected external family profiles. See
[asset families](asset-families.md) for the data contract and limits. A verified
draft preserves uncertainty and does not establish exhaustive references or
free space. New grammar witnesses outside the current asset-map codec enum
remain labelled in the report sidecar.

`swankit tiles SNAPSHOT --snapshot --line-ports PORTS --output PNG` accepts
144 consecutive 256-byte port rows, one per visible scanline. It composes those
rows over the snapshot's single RAM image with the existing `ws-gfx` renderer.
This captures scroll/window/register changes; intra-frame palette RAM and tile
updates still require additional RAM evidence. Use `--color` for a color hardware
capture, independently of the saved value of a mono-only/unavailable register.
`tools/capture-scenes.lua` can capture existing states, input replays, RAM, ports,
screenshots and (with `RASTER=1`) scanline ports through the emulator debugger API.
Its environment inputs are described in the script; assets remain external.

## Offline distributions

The complete packet includes this guide, schemas and linked crate guides.
See [offline installation and first operation](distribution.md) for platform
requirements, artifact/source binding and a synthetic tile example. Use exact
supported command paths such as `swankit extract sound --help` for syntax.
Unknown actions and malformed option requests return an error.

`lz-word-counted` uses a nonzero little-endian command count, a word-command table and a separate literal pool. It refuses missing produced history, source-window crossing and decoded output overflow. The definition offset anchors the 64 KiB source window. This selects logical software word expansion only; it does not establish hardware transfer behavior or runtime banking.

## Common format search

Use `swankit assets search ROM --output leads.json` for one input, or
`swankit assets search-corpus MANIFEST --output DIRECTORY --jobs 8` for a
checkpointed batch. These produce leads, not verified asset maps. See the
[format-search guide](format-search.md) for strict options, capture/reader
patterns, resource budgets and resume identity checks.

### Explicit unit-count token extraction

`lzss-be-units` uses a positive big-endian unit count and low-bit-first flags
with set bits selecting literals. Its direct packed distance/length fields are
converted into the existing `lzss-12` representation before decoding. It is a
different stored grammar from `lzss-msb-distance12`.

```json
{"schema":"swankit-codec-def/1","codec":"lzss-be-units",
 "offset":0,"length":4096,"max_output":65536,
 "unit_size":16,"source_width":16,
 "original_sha256":"REPLACE_WITH_64_HEXADECIMAL_DIGITS"}
```

```sh
swankit extract codec input.bin --def unit-codec.json --output decoded.bin --json
```

`length` is the bounded input cap, rather than a claim about consumed length.
The required `unit_size` and `source_width` accept only 16 or 32.
The required SHA-256 identifies the complete original input and is checked before
output creation. Optional `decoded_size` must agree with the header. History is
empty; the other codec's history, flag, fill and addressing settings must retain
their defaults. Unit/width/identity fields are refused on other codec selectors.

The positive header-derived length must fit `max_output` and 65,536 bytes;
source width 16 additionally refuses lengths above 65,535. The decoder refuses
zero distance, references before produced output, truncated input and matches
crossing the declared output. It does not emulate source wrapping or clipping.
A zero header is an error. A successful static decode does not establish a
resource identity, runtime call path or editing permission.

Existing output/overwrite behavior is retained. JSON success keeps
`details.consumed` and adds `details.provenance` with schema
`swankit-codec-extraction/1`: original size/hash, selected parameters, original
stored consumption/hash, normalized consumption/hash and decoded size/hash.
Original consumption includes the two-byte header and excludes unused suffix
bytes; normalized consumption is a separate measure. JSON refusals for this
selector use the same schema, `status: "refused"`, a stable `reason`, and an
explanatory `error`. Earlier selectors retain their previous output envelopes.
This operation adds no encoder, asset-map codec/editing policy or Python tag.
