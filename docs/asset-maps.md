# Asset maps

An asset map lists the located assets of one ROM image: where each asset is stored, how it is encoded, how it relates to other assets, every known pointer reference, and the evidence for it. Pair a ROM with its asset map to extract every listed asset or replace assets by ID.

`ws-assets` and the `swankit` CLI use the universal **`formatkit.asset-map.v1`** schema ([JSON Schema](schemas/formatkit.asset-map.v1.schema.json)) and also accept the legacy `swankit-asset-map/1` schema ([legacy JSON Schema](asset-map.schema.json)). Use `swankit map convert` to convert between the two schemas.

Format grammars stay with their owner crates (`ws-gfx`, `ws-compress`, `ws-text`, `ws-sound`, `ws-patch`, `ws-rom`); `ws-assets` adds placement policy only. Per-ROM maps live outside this repository (see the [WonderSwan Wiki JSON API](https://jidoughost-tl.github.io/wonderswan-wiki/data/rom-index.json)).

---

## Universal schema: `formatkit.asset-map.v1`

The universal cross-kit schema is formally defined in [schemas/formatkit.asset-map.v1.schema.json](schemas/formatkit.asset-map.v1.schema.json). Unknown fields are rejected (`additionalProperties: false`) on the root object, `media`, `media.fingerprint`, `free_space[]`, `entries[]`, and `entries[].references[]`.

### Top-level fields

| Field | Required | Meaning |
| --- | --- | --- |
| `schema` | yes | Always `"formatkit.asset-map.v1"` |
| `schema_version` | yes | Always `1` |
| `kit` | yes | Originating kit identifier (`"swankit"` for WonderSwan) |
| `media` | yes | Media descriptor: `kind` (`"flat-rom"`, `"filesystem-disc"`, `"filesystem-rom"`), `fingerprint` (`rom_sha256`, `pvd_sha256`, `main_exe_sha256`), optional `total_bytes` and `file_count` |
| `free_space` | no | Array of `{ offset, size, bank?, note? }` relocation ranges |
| `shared` | no | Shared resources (`charmaps`, `palettes`, `screens`, plus kit-specific extras) |
| `entries` | yes | Array of located/identified entries (below) |

### Entry fields (`entries[]`)

| Field | Required | Meaning |
| --- | --- | --- |
| `id` | yes | Unique non-empty entry identifier (`[A-Za-z0-9._-]`) |
| `offset` | no | Byte offset in flat ROM media (required for `flat-rom` mapped entries) |
| `path` / `lba` | no | Path or LBA for filesystem/disc media |
| `size` | yes | Stored byte length |
| `reserved_capacity` | no | Optional proven total owned slot capacity in bytes from `offset` |
| `sha256` | no | Lowercase 64-hex SHA-256 of the stored bytes |
| `status` | yes | `"mapped"` (extractable/editable), `"identified"`, `"opaque"`, or `"unknown"` |
| `format_id` | no | Canonical format identifier (e.g. `"ws.tiles.4bpp-packed"`, `"ws.palette.rgb444"`, `"ws.text.script-sjis"`, `"ws.codec.lzss-12"`) |
| `entropy` | no | Shannon entropy in `0.0..=8.0` |
| `code_refs` | no | Loader or routine addresses referencing this entry |
| `references` | no | Pointer reference records `{ at, width, endian, form, shift?, add?, bank?, note? }` |
| `mapping` | no | Decode/edit descriptor: `kind` (`"raw-image"`, `"raw-audio"`, `"compressed"`, `"exe-indexed"`, `"companion"`, `"opaque"`), optional `params`, `paired_with`, `relations`, `inner_format`, `opaque_class`, `evidence` |
| `verified` | no | `true` when verified against the target ROM |

### Minimal WonderSwan example

```json
{
  "schema": "formatkit.asset-map.v1",
  "schema_version": 1,
  "kit": "swankit",
  "media": {
    "kind": "flat-rom",
    "fingerprint": {
      "rom_sha256": "0000000000000000000000000000000000000000000000000000000000000000"
    },
    "total_bytes": 524288
  },
  "entries": [
    {
      "id": "title_palette",
      "offset": 4096,
      "size": 32,
      "status": "mapped",
      "format_id": "ws.palette.rgb444",
      "mapping": {
        "kind": "raw-image",
        "inner_format": "palette"
      }
    },
    {
      "id": "dialogue_0",
      "offset": 8192,
      "size": 256,
      "status": "mapped",
      "format_id": "ws.text.script-sjis",
      "mapping": {
        "kind": "opaque",
        "inner_format": "text",
        "opaque_class": "script",
        "params": {
          "format": {
            "text_format": "script-sjis",
            "line_break": [13, 10],
            "terminators": [[0]]
          }
        }
      }
    }
  ]
}
```

### Converting between schemas

```sh
# Convert legacy swankit-asset-map/1 to formatkit.asset-map.v1 (offline, requires explicit lengths)
swankit map convert --in legacy.map.json --out universal.map.json --to formatkit-v1

# Convert and verify with ROM hashes and entropy populated
swankit map convert --in legacy.map.json --out universal.map.json --to formatkit-v1 --rom game.wsc

# Convert formatkit.asset-map.v1 back to swankit-asset-map/1
swankit map convert --in universal.map.json --out legacy.map.json --to v1 --force
```

---

## Batch replacement and code mods

`swankit assets replace-batch` combines asset replacements and first-class code mods in one atomic ROM build with a single footer checksum recomputation:

```json
{
  "code_mods": [
    {
      "label": "bypass_check",
      "offset": "0x1234",
      "bytes": "90 90",
      "expected": "74 05"
    },
    {
      "label": "routine_hook",
      "patch": "patches/hook.bps"
    }
  ],
  "replacements": [
    { "id": "title_tiles", "input": "edited/title_tiles.png" }
  ],
  "order": "code-mods-first",
  "allow_overlap": false
}
```

- Every compression codec in `ws-compress` and `ws-assets` supports both decoding and re-encoding on replacement (except read-only `ws-lzs2` containers).
- Raw code hunks verify optional `expected` bytes against the ROM before writing.
- External `patch` entries support both `.ips` and `.bps` (`BPS1`).
- `"patches"` and `"hunks"` are accepted as aliases for `"code_mods"`, and `"from"` is accepted as an alias for `"input"`.
- Byte-range collisions between code mods and queued asset replacements fail cleanly unless `--allow-overlap` (or `"allow_overlap": true`) is specified.

---

## Commands

Replacement requires a ROM of at least 64 KiB (65,536 bytes); smaller mapped buffers can verify and extract. Asset replacements and relocated references must stay outside the ROM footer. Replacement always recomputes the sum of all bytes except the final two modulo 65,536 and writes that little-endian checksum into the final two bytes.

```sh
swankit map verify ROM MAP [--json]
swankit map markdown MAP
swankit assets verify ROM MAP [--json]
swankit assets extract ROM MAP OUTDIR [--upright] [--force] [--json]
swankit assets export ROM --asset-map MAP -o OUTDIR [--upright] [--force] [--json]
swankit assets replace ROM MAP --id ID --from FILE -o PATCHED \
  [--text-framing lf] [--ips PATCH] [--map-out MAP] [--allocate] [--upright] [--force] [--json]
swankit assets replace-batch ROM MAP --spec SPEC.json -o PATCHED \
  [--ips PATCH] [--map-out MAP] [--allocate] [--upright] [--allow-overlap] [--force] [--json]
```

### Extraction and verification

- **`extract` / `export`** writes PNG for tiles (sheet), tilemaps (rendered through tile and palette relations), palettes (swatch), fonts (sheet), and screens; UTF-8 `.txt` plus `.codes.tsv` (raw code units and cell text) for text; WAV for PCM; raw bytes for other assets and decoded compressed graphics; and `index.json` (offset, stored and decoded length, decoded SHA-256, files, and reference count per asset). A tilemap without a tile relation is extracted as raw words (`rendered: false`). Failing assets are listed in the index and the command exits non-zero.
- **`assets verify`** checks that every asset decodes and renders or parses, every range lies in the ROM, ranges overlap only where declared, free space lies outside assets and holds its declared fill, and every reference holds the value its encoding gives for the asset's offset. It reports mapped bytes (union), bytes by kind, and bytes by confidence, exiting non-zero on any error.

### Text framing and binary replacement

Each exported text `.txt` contains one decoded string followed by one framing LF byte (`0a`), even when the string is empty or ends in CR or LF. It is not a line-per-string table. The `.codes.tsv` companion records source code units and their spellings; it is not replacement binary data.

Default `.txt` import strips one optional final LF, then one optional final CR (even without an LF). This handles editor CRLF endings, but can drop a content CR (for example, payload `41 0d 00` exports as `41 0d 0a` and default import produces `41 00`). Pass `--text-framing lf` to remove only one optional final LF and preserve all remaining CR and LF characters (keeping the whole string intact if there is no final LF). To encode a trailing content LF, keep the extra framing LF after it; for trailing CRLF, end the file with CR LF LF. `--text-framing` accepts only `lf` and applies only to `.txt` replacement of a text asset.

```sh
swankit assets extract cartridge.wsc assets.json extracted
# Edit extracted/message.txt with byte-preserving newline settings.
swankit assets replace cartridge.wsc assets.json --id message \
  --from extracted/message.txt --text-framing lf \
  -o edited.wsc --map-out edited-assets.json
swankit assets extract edited.wsc edited-assets.json checked
```

For exact decoded payload bytes, supply a file with an extension other than `.txt` or `.png` (such as `message.bin`) without `--text-framing`. Include encoded character/control bytes and terminators; for compressed assets, supply the decoded bytes before recompression.

### Image, tilemap, and font replacement

`replace` accepts the asset's decoded form: a PNG laid out as `extract` wrote it (tile sheet, tilemap rendering, font sheet, or `rgb444` swatch), a `.txt` in the charmap's spelling, a `.strings.json` record patch, or any other file as raw decoded bytes.

- Pixels map to the cell's palette (exact color first, otherwise nearest; the count of nearest matches is reported).
- A tilemap edit rewrites the tiles it draws and leaves map words alone; a tile drawn by several cells must receive identical pixels unless `--allocate` is passed. With `--allocate`, the version equal to the original tile (or the most used one) keeps the slot, and each differing version takes a declared free tile from a loaded tiles asset; the cells drawing it are rewritten to that slot and the updated map no longer lists the tile as free. Too few free tiles is refused.
- Text edits preserve every unchanged source token byte for byte (hidden control operands, attribute bits, aliases); only the edited span is canonically encoded, keeping the hidden attribute bits (`glyph_mask`) of the source glyph at the same position.
- For a tile sheet without a count header, transparent cells after the last tile are padding; replacement keeps the original tile count and refuses nontransparent pixels in those cells.
- Font PNG replacements preserve extracted sheet geometry, glyph row/column order, explicit tile offsets, and stride padding; contradictory edits to aliased source bytes are rejected.

### Placement, `reserved_capacity`, and relocation

1. The payload is re-encoded with the asset's codec.
2. When it fits the owned allocation, it is written in place (the tail is filled with `pad` when declared, otherwise left unchanged; a self-delimited stream's declared length becomes its new consumed extent).
3. When it does not fit, it is relocated only if `references_complete` is `true` and every reference can express a position in a declared free range (implied bits, alignment, far windows; a stream never newly crosses a 64 KiB bank), first fit. References are rewritten, the old range is added to the output map's free space, and the used free range shrinks. Otherwise the command refuses and writes nothing.
4. Apart from the final two checksum bytes, nothing is written outside the asset's range, a free range, or a declared reference. `--ips` writes an IPS patch against the input; `--map-out` writes the updated map.

**`reserved_capacity` rules:**
- `reserved_capacity` separates placement budget from exact stream consumption. It is a total allocation from `offset` (not additional bytes after `length`), and must be declared only with evidence that the asset owns the entire allocation. It must contain the stored extent, stay inside the ROM and outside the footer, and never overlap declared free space or another asset/reservation.
- Maps without `reserved_capacity` remain valid: their current decoded stored extent is the placement budget. When a self-delimited stream shrinks, replacement records the original extent as `reserved_capacity` in the returned map so later edits or undo/redo can still fit.
- Externally sized codecs such as Okumura keep their declared carrier length on an in-place replacement (for example, a 41-byte carrier may hold a 9-byte encoding after a smaller edit while `length` and `stored_length` stay 41, leaving the tail within the owned allocation). Do not infer unused space as free space.
- Relocation allocates only the new encoded extent from declared free space and clears the old reservation. The old stored extent becomes free; any unused reserved tail is conservatively left unallocated. Always keep the returned map paired with its output ROM.

---

## Format parameters and codecs

### Asset kinds and format fields

- **`tiles`**: `bpp` (`2` or `4`), `layout` (`planar`/`packed`), preview `width` (columns), `palette_index` with `relations.palette`, optional `free_tiles` (`first`, `count` runs of unused tiles for `replace --allocate`), and optional `header: "u16-count"` (little-endian tile count stored before the tiles; checked on decode and rewritten on replace so the set may grow or shrink).
- **`tilemap`**: `width`, `height` in cells; `entry` (`ws-word`: tile 0–8, palette 9–12, bank 13, flips 14–15, with `color: false` ignoring bank; `byte`: tile plus `tile_base` and OR-ed `attributes`; or `index12-flip`: 12-bit index, flips 14–15, palette from `palette_index`); optional `header: "u16-width-height"`. `relations.tiles` places tile assets at VRAM slots in load order; `relations.palettes` places palette assets at `palette_index`.
- **`palette`**: `palette_format` `rgb444` (32-byte color RAM records) or `mono-lut` (2-byte port `20+2p` pairs with `shades` from ports `1C–1F`).
  For `rgb444` and `rgb444-4color`, verification reports corruption when more than 5% of words have nonzero upper nibbles. If an independent capture documents those bits, set `format.rgb444_high_nibbles` to one integer from 0 through 15 per decoded word in storage order. Verification then requires an exact match, including zeros and sequence length.
- **`font`**: `bpp` (`1`/`2`/`4`), `tiles_wide`, `tiles_high`, `order` (`row`/`column`), `count`, `stride`, `tile_offsets`, sheet `width`, plus `advance` and `glyph_widths` for line measurement.
- **`text`**: `relations.charmap`, optional `pad` to fill unused slot tail, and optional box limits (`line_width` in pixels, `lines` per page, `page_break` decoded spelling). `replace` refuses edits exceeding box limits unless `--force` is passed (which writes and reports a warning).
- **`pointer-table`**: `pointer` (encoding), `stride`, `pointer_offset`, `count`, and `relations.targets` (each listed target receives the entry as a reference).
- **`pcm`**: `sample_rate` (unsigned 8-bit samples, extracted as WAV).
- **`sprite-table`**: `entry: "ws-oam"` (attribute word: tile 0–8, palette 9–11 mapped to 8–15, window 12, priority 13, flips 14–15; then Y, X), `count` records (up to 128). Extracted as sprites on a transparent 224×144 PNG plus records.

**Screens** compose like WonderSwan hardware display layers: back color, Screen 1 layers (default), low-priority sprites, Screen 2 layers (`screen: 2`), and high-priority sprites (concatenated in sprite-RAM order, earliest opaque pixel wins, at most 32 sprites per line). `sprite_window` (ports `0C–0F`, inclusive) clips sprites per their window bit; `wrap` wraps layer coordinates modulo 256.

### Codec notes

- **`ws-lz-u8-zero`**: Zero-terminated byte-command grammar. Stored extent includes the zero command; omit `length` to stop at it, or match consumed extent exactly. Uses no external history.
- **`ws-lz-word16-msb`**: Starts at its mode byte (excluding any carrier prefix). Mode `0` is a u16 literal count; nonzero mode uses MSB-first flag words and a zero match token. Declared `length` must equal consumed extent. Deterministic encoder emits counted literals through 65,535 bytes or literal flags for 65,536 bytes.
- **`ws-lz-word-counted`**: Expands counted little-endian word commands with a separate literal pool (literal words, literals followed by a match, or a match in produced word history). Zero command counts and missing initial history are refused. Consumption includes the header, command table, and used pool bytes; maps require exact declared extent. Decoding and literal-only encoding must fit the current 64 KiB source window and output is bounded to 64 KiB.
- **`ws-lzss-u16-zero`**: Requires `destination` (u16 offset) and `prehistory` (`low5-prefix`, `low8-prefix`, or `zero-until-start`). Its u16 decoded size defines the stored extent when `length` is omitted.
- **`ws-lzss-12`**: Requires `decoded_length` and `history` (array of at most 4,096 byte integers immediately preceding the destination, oldest-to-newest; use `[]` for none). Carrier size must stay unchanged on replacement.
- **`ws-lzs2`**: Four-byte signature container (little-endian decoded length at offset 4, token length at offset 8, tokens after 16-byte header). Stored extent includes header and exact token span. Supports verification, extraction, and replacement.

---

## References

A linear reference stores `((anchor(target) + add) >> shift) mod 2^(8 * width)` at `at` (`endian`, `anchor` `file` or `chip`, where `chip` = file offset plus start padding of a short image).

- Bits above `width` are implied by the referencing code (such as a bank register): a relocated target must keep them.
- Bits below `shift` come from a companion reference; `companion: true` marks a reference whose upper bits come from another reference of the same asset (so relocation may change them because the companion is rewritten too).
- `align` requires target alignment; `below` is an exclusive upper bound on the stored value checked on rewrite.
- A far reference (`form: "far"`, `width: 4`) is an `offset16 + segment16` pair into the 64 KiB window starting at file offset `window`, seen by the CPU at `segment_base` (`normalize: "paragraph"` writes offsets below 16; `"segment"` keeps the segment at `segment_base`).
- `add` designates a byte before the asset (such as a count word or header) without changing the asset's own range.

---

## Evidence and coverage

Assets come from ROM data located through loader code (call sites, pointer tables) or traces of ROM bytes reaching VRAM, RAM, or sound — never from screen captures. Mapped bytes over total ROM size measure coverage; confidence (`high`/`medium`/`low`) separates loader-proven entries from trace matches.

For supplied segment/base and bank parameters, [conditional table source resolution](table-parameters.md) can produce an exact raw candidate map before running extraction.

---

## Legacy schema: `swankit-asset-map/1`

Legacy `swankit-asset-map/1` documents ([asset-map.schema.json](asset-map.schema.json)) remain supported by all CLI commands. Convert them to `formatkit.asset-map.v1` with `swankit map convert --to formatkit-v1`. Numbers are JSON integers or `0x` strings; unknown fields are errors.

### Legacy document fields

| Field | Meaning |
| --- | --- |
| `schema` | `"swankit-asset-map/1"` |
| `rom` | `sha256` and `size` of the target ROM image, plus free `label`. Every command refuses another image. |
| `charmaps` | Named character maps: `builtin` (a `ws-text` definition ID), `file` (relative to the map: `swankit-charmap/1`, `swankit-text-def/1`, or TSV), or `inline`. |
| `palettes` | Named inline palettes (`#rrggbb` lists, 16 per hardware palette) for colors set by code immediates rather than ROM data. |
| `free_space` | `offset`, `length`, optional uniform `fill`: the only places relocation may write. |
| `assets` | Located assets array (below). |
| `screens` | Composed screens: tilemap `layers` (`screen` 1/2, `wrap`) and `sprites` (optional `sprite_window`) over `back_color`. |
| `coverage` | Free notes on what is and is not mapped. |

### Legacy asset fields (`assets[]`)

| Field | Meaning |
| --- | --- |
| `id` | Stable unique ID (`[A-Za-z0-9._-]`). |
| `kind` | `tiles`, `tilemap`, `palette`, `font`, `text`, `pointer-table`, `music`, `sound-effect`, `pcm`, `data-table`, `sprite-table`, `other`. |
| `offset`, `length` | File offset and declared stored/carrier length. `length` may be omitted for terminated codecs and text. |
| `reserved_capacity` | Optional proven total owned allocation in bytes from `offset`. |
| `codec`, `codec_params` | `raw` (default) or `ws-lz-rle-7f`, `ws-lz-bits-16`, `ws-lz-u8-zero`, `ws-lz-word16-msb`, `ws-lz-word-counted`, `ws-okumura-lzss` (`decoded_length`, `bit_order`, `ring_fill`), `ws-lzss-u16-zero`, `ws-lzss-12`, or `ws-lzs2`. |
| `address` | Descriptive CPU view (`window` c0/c2/c3, `bank`, `segment`, `offset`). |
| `format` | Kind-specific format parameters (see [Format parameters and codecs](#format-parameters-and-codecs)). |
| `relations` | `tiles` (with VRAM slot `at`, optional `skip`), `palette` / `palettes`, `charmap`, `font`, `pointer_table`, `targets`. |
| `references` | Pointer reference records. |
| `references_complete` | Declares that listed references (plus pointer-table entries) are exhaustive; required for relocation. |
| `overlaps` | IDs whose byte ranges may overlap this asset. |
| `confidence`, `evidence` | `high`/`medium`/`low`; `loader`, `trace`, `notes`. |
