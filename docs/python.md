# Python API

The `swankit` Python package provides native bindings (Python 3.11+, `abi3`) to the Rust core for ROM inspection, detection, codecs, tile/palette decoding, text definitions, sound previews, transactional save editing, and IPS/BPS patching.

## Install

### Linux x86-64 (prebuilt wheel)

Download the Linux x86-64 wheel (`swankit-*-cp311-abi3-manylinux_*_x86_64.whl`) from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases) and install it with `pip`:

```sh
python3 -m pip install ./swankit-*.whl
```

For offline environments (such as an extracted [offline release packet](distribution.md)), install without network access:

```sh
python3 -m pip install --no-index --no-deps ./swankit-*.whl
```

### Optional Pillow dependency

Core tile decoding returns raw RGBA bytes with zero Python dependencies. To convert `Image` objects into Pillow images with `swankit.to_pil(image)`, install Pillow separately:

```sh
python3 -m pip install pillow
```

### macOS and Windows

Prebuilt wheels are currently published for Linux x86-64 only. On macOS or Windows, either:
- Use the prebuilt cross-platform `swankit` CLI with `--json` from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases), or
- Build the wheel from source with `maturin` and Rust 1.94.1 (`cd crates/swankit-py && maturin build --release`).

The wheel ships with inline type stubs (`__init__.pyi`) and `py.typed`.

## Python vs. CLI scope

| Feature | Python (`swankit`) | CLI (`swankit`) |
| --- | --- | --- |
| ROM header facts & content detection | Yes (`rom_facts`, `detect`) | Yes (`info`, `detect`, `checksum`) |
| Saves (decode, verify, edit, fix) | Yes (`SaveDefinition`, `SaveContext`) | Yes (`save decode`/`set`/`fix`) |
| Tiles, palettes, optional Pillow export | Yes (`tiles`, palettes, `to_pil`) | Yes (`tiles`, `ppu split`) |
| Text definitions & font atlases | Yes (`TextDefinition`) | Yes (`extract text`/`font`) |
| Codecs (`lz-bits-16`, `lz-rle-7f`, `okumura-lzss`) | Yes (`encode`, `decode`) | Yes + extended codec definitions (`lzss-12-ext`, `lzss-be-units`, etc.) |
| Sound waves, PCM preview, definitions | Yes (`Wave`, `Pcm`, `pcm_preview`, `sound_extract`) | Yes + 33 auto-detected ROM sound drivers (`sound list`/`render`/`render-all`) |
| IPS & BPS patches | Yes (`ips_*`, `bps_*`) | Yes (`patch create`/`apply`, `replace-batch`) |
| Asset maps, batch mods, format search | Not exposed (use CLI `--json`) | Yes (`map`, `assets`, `search`) |
| Serial `link` & WonderGate tools | Not exposed | Yes (`link`, `wg-server`, `wg-adapter`) |

## Quick examples

### Facts, detection, and codecs

```python
from pathlib import Path
import swankit

rom = Path("cartridge.wsc").read_bytes()
facts = swankit.rom_facts(rom)
print(facts.size_bytes, facts.checksum_ok, facts.to_dict())
print(swankit.detect(rom, "wsc").to_dict())

packed = swankit.encode("lz-bits-16", b"sample sample")
result = swankit.decode("lz-bits-16", packed + b"padding")
assert result.data == b"sample sample"
assert result.consumed == len(packed)
```

Codecs are selected explicitly: `"lz-bits-16"`, `"lz-rle-7f"`, or `"okumura-lzss"`. Terminated codecs accept optional prior `history`; `"okumura-lzss"` requires `decoded_size` and accepts `bit_order` (`"lsb-first"` or `"msb-first"`) and `fill`. Input encoding and decoded output are bounded to 65,536 bytes.

### Tiles, palettes, and text

```python
from pathlib import Path
import swankit

image = swankit.tiles(bytes(16), "2bpp", columns=1)
assert (image.width, image.height, len(image.rgba)) == (8, 8, 256)

# Pillow is imported only when to_pil() is called.
swankit.to_pil(image).save("tile.png")

palette = swankit.color_palette(Path("palette.dat").read_bytes(), index=0)
image = swankit.tiles(bytes(32), "4bpp-planar", palette=palette, columns=1)

text = swankit.TextDefinition(Path("text-definition.json").read_text(encoding="utf-8"))
decoded = text.decode(b"\x01\x02\x00")
print(decoded.text, decoded.normalized, decoded.consumed)
assert text.encode_tokens(decoded) == b"\x01\x02\x00"
print(text.dump(rom, "labels"))
```

Tile formats are `"2bpp"`, `"4bpp-planar"`, and `"4bpp-packed"`. Palettes are RGBA bytes from `color_palette`, `mono_palette`, or `grayscale`. Text definitions follow [text definitions](text-definitions.md); all text offsets are relative to the supplied `bytes`.

### Sound previews and patches

```python
from pathlib import Path
import swankit

wave = swankit.Wave(bytes(16))
pcm = wave.to_pcm(24000)
print(pcm.samples, pcm.sample_rate, pcm.channels)
Path("preview.raw").write_bytes(pcm.s16le())

patch = swankit.ips_create(b"before", b"after")
assert swankit.ips_apply(b"before", patch) == b"after"

bps = swankit.bps_create(b"before", b"after")
assert swankit.bps_apply(b"before", bps) == b"after"
```

- `Wave` unpacks the low nibble before the high nibble into 32 values in `0..15`. `Wave.to_pcm(sample_rate)` returns one mono cycle with signed samples `(n - 8) * 4096` (range `-32768..28672`); `sample_rate` labels the cycle without resampling.
- `unsigned_pcm(data, sample_rate)` maps each unsigned byte with `(n - 128) * 256` at an explicit positive source rate.
- `Pcm.s16le()` serializes signed 16-bit little-endian samples without a WAV header.
- `pcm_preview` renders a four-wave bank and ordered `(frame, port, value)` writes to bounded 24 kHz stereo PCM (`coupled=True` selects the listening preview convention).

### Transactional save editing

First generate the synthetic save inputs with the runnable [save example](../examples/saves/run.py) (see [complete save walkthrough](save-definitions.md#run-complete-synthetic-examples)):

```sh
python3 examples/saves/run.py --cli ./swankit --out save-example-output
```

Then decode, verify, edit, and write the updated save image to a new file:

```python
from pathlib import Path
import swankit

save = swankit.SaveDefinition(Path("examples/saves/single.json").read_text(encoding="utf-8"))
original = Path("save-example-output/single.eep").read_bytes()

print(save.fields, save.decode(original), save.verify(original))
changed = save.set_field(original, field=0, value=7)

assert save.decode(changed)["valid"] and save.decode(changed)["value"] == 7
assert [i for i, (a, b) in enumerate(zip(original, changed)) if a != b] == [1, 15]

with Path("my-python-edited.eep").open("xb") as output:
    output.write(changed)
```

Save editing rules:
- `set_field` always requires the unmodified input to hold a usable record before editing or repairing.
- `repair=True` (default) repairs checksums/records transactionally. `repair=False` changes only the stored field while still enforcing constraints and the post-edit usability check (matching CLI `--no-repair`).
- `skip_validation=True` explicitly bypasses v2 semantic constraints and the post-edit usability check while keeping storage bounds and byte representation checks.
- `all_copies=True` applies an edit to every member of a declared v2 copy group.
- `fix` validates the repaired image before returning new `bytes`.
- `verify` returns positive validity evidence or `None`; inspect `checks_failed` and individual decoded validity flags when evaluating redundant records.
- Pass `SaveContext` (`swankit-save-context/1` JSON) to save operations and `detect` when external lookup tables or companion images are needed.

## API reference summary

### ROM, detection, and codecs

| Function / Class | Signature | Description |
| --- | --- | --- |
| `rom_facts` | `rom_facts(data: bytes) -> RomFacts` | Parses WonderSwan ROM footer (`size_bytes`, `checksum_ok`, `color`, `game_id`, `publisher_id`, `declared_rom_bytes`, `save_bytes`, `to_dict()`). |
| `detect` | `detect(data: bytes, extension: str \| None = None, *, name: str = "save", context: SaveContext \| None = None) -> Detection` | Content-based format detection (`selected`, `confidence`, `candidates`, `to_dict()`). |
| `decode` | `decode(codec: str, data: bytes, *, max_output: int = 65536, history: bytes \| None = None, decoded_size: int \| None = None, bit_order: str = "lsb-first", fill: int = 0) -> DecodeResult` | Decodes a supported codec stream (`data`, `consumed`). |
| `encode` | `encode(codec: str, data: bytes, *, bit_order: str = "lsb-first", fill: int = 0) -> bytes` | Deterministically encodes bytes with a supported codec. |

### Graphics and text

| Function / Class | Signature | Description |
| --- | --- | --- |
| `tiles` | `tiles(data: bytes, format: str = "2bpp", *, palette: bytes \| None = None, columns: int = 16, scale: int = 1, tiles_wide: int = 1, tiles_high: int = 1, column_major: bool = False, max_bytes: int = 67108864) -> Image` | Decodes tiles into an RGBA `Image` (`width`, `height`, `rgba`). |
| `color_palette` | `color_palette(data: bytes, index: int = 0) -> bytes` | Decodes an RGB444 color palette to RGBA bytes. |
| `mono_palette` | `mono_palette(ports: bytes, index: int = 0) -> bytes` | Decodes a monochrome palette from port bytes. |
| `grayscale` | `grayscale(colors: int) -> bytes` | Builds a diagnostic grayscale RGBA palette. |
| `to_pil` | `to_pil(image: Image) -> PIL.Image.Image` | Converts an `Image` to a Pillow image (imports Pillow lazily). |
| `TextDefinition` | `TextDefinition(definition_json: str)` / `TextDefinition.builtin(id: str)` | Methods: `decode(data) -> TextResult`, `encode(text, *, max_bytes=65536) -> bytes`, `encode_tokens(decoded) -> bytes`, `dump(data, table) -> dict`, `font(data, font, *, columns=16) -> Image`, `to_dict() -> dict`. |

### Sound, saves, and patches

| Function / Class | Signature | Description |
| --- | --- | --- |
| `Wave` / `waves` | `Wave(data: bytes)` (`samples`, `to_pcm(sample_rate=24000)`) / `waves(data: bytes) -> list[Wave]` | Decodes 16-byte WonderSwan wave RAM entries. |
| `unsigned_pcm` | `unsigned_pcm(data: bytes, sample_rate: int) -> Pcm` | Decodes unsigned 8-bit PCM to signed 16-bit `Pcm`. |
| `pcm_preview` | `pcm_preview(wave_bank: bytes, writes: Sequence[tuple[int, int, int]], frames: int, *, coupled: bool = False) -> Pcm` | Renders ordered register writes to bounded 24 kHz stereo `Pcm`. |
| `sound_extract` | `sound_extract(data: bytes, definition_json: str) -> dict[str, Any]` | Evaluates a `swankit-sound-def/1` definition for waves, PCM, or sequences. |
| `SaveContext` | `SaveContext(definition_json: str \| None = None)` | Holds `swankit-save-context/1` lookup tables and companion images. |
| `SaveDefinition` | `SaveDefinition(definition_json: str)` / `SaveDefinition.builtin(id: str)` | Properties: `id`, `fields`. Methods: `accepts_size(size)`, `decode(data, *, name="save", context=None)`, `verify(...)`, `set_field(data, field, value, *, all_copies=False, skip_validation=False, repair=True, name="save", context=None)`, `fix(...)`, `to_dict()`. |
| `save_definitions` | `save_definitions() -> list[str]` | Lists bundled neutral save definition IDs. |
| `ips_create` / `ips_apply` | `ips_create(base: bytes, target: bytes) -> bytes` / `ips_apply(base: bytes, patch: bytes, *, allow_growth: bool = False, allow_overlap: bool = False, max_output: int = 67108864) -> bytes` | Creates and applies IPS patches with explicit growth/overlap policy. |
| `bps_create` / `bps_apply` | `bps_create(base: bytes, target: bytes) -> bytes` / `bps_apply(base: bytes, patch: bytes, *, max_output: int = 67108864) -> bytes` | Creates and applies BPS (`BPS1`) patches. |

### Exceptions

| Exception | Base class | Meaning |
| --- | --- | --- |
| `SwankitError` | `ValueError` | General toolkit error preserving the complete Rust display message. |
| `ResourceLimitError` | `SwankitError` | Input, output, or allocation bound exceeded. |
| `UnsupportedError` | `SwankitError` | Operation or format not supported by the current binding or feature set. |

Python argument conversion failures raise standard `TypeError` or `OverflowError`.

## Building from source and CI

For containerized wheel builds (`tools/python-container.sh`), synthetic pytest gates, and external frozen corpus parity validation, see [CONTRIBUTING.md](../CONTRIBUTING.md).
