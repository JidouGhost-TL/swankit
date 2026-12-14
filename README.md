# swankit

A WonderSwan format toolkit with a standalone CLI, Rust libraries, and Python bindings for inspecting ROMs, editing saves, extracting and replacing mapped assets, rendering soundtracks, and building patches. ROMs, save images, and per-ROM asset maps are not included.

- **Guides & walkthroughs:** [Swankit guide on the WonderSwan wiki](https://jidoughost-tl.github.io/wonderswan-wiki/guides/swankit) and [Swankit CLI examples](https://jidoughost-tl.github.io/wonderswan-wiki/guides/swankit-examples)
- **Public ROM index & asset maps API:** Fetch per-ROM metadata, save definition IDs, and asset maps from the WonderSwan Wiki JSON API:
  - ROM index: `https://jidoughost-tl.github.io/wonderswan-wiki/data/rom-index.json`
  - Per-ROM asset maps: `https://jidoughost-tl.github.io/wonderswan-wiki/data/asset-maps/<slug>.json`
- **Community & support:** Discuss WonderSwan reverse engineering and modding, report bugs, or ask for help on your project in our [Discord](https://discord.gg/VswKtaKyhv) (`https://discord.gg/VswKtaKyhv`).

## Quick start

Download the latest CLI archive for Linux x86-64, Windows x86-64, macOS Apple Silicon, or macOS Intel from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases), extract it, and run the executable directly:

```sh
./swankit --version
./swankit --help
```

On Windows PowerShell, run `.\swankit.exe --version`. Releases also include a Linux x86-64 wheel for Python 3.11+. See the [offline distribution guide](docs/distribution.md) for installation and platform details.

Try a zero-ROM smoke test first (generates 16 synthetic 2bpp tile bytes and renders an 8×8 PNG):

```sh
python3 -c 'from pathlib import Path; Path("tile.bin").write_bytes(bytes([128, 0]) * 8)'
./swankit tiles tile.bin --format 2bpp --length 16 --columns 1 --output tile.png
```

On Windows PowerShell, use `.\swankit.exe tiles ...` instead of `./swankit`.

The examples below assume `swankit` is on your `PATH` and operate on your own ROM/save files. Keep original files intact and write edits to new paths.

```sh
# Inspect cartridge header, size, and checksum
swankit info cartridge.wsc --json

# Verify, extract, and replace mapped assets (fetch per-ROM maps from the Wiki JSON API)
swankit assets verify cartridge.wsc assets.json --json
swankit assets extract cartridge.wsc assets.json extracted
swankit assets replace cartridge.wsc assets.json --id ASSET_ID --from edited.png \
  -o edited.wsc --map-out edited-assets.json

# Decode, edit, and repair save images (choose a definition and field by its documented meaning)
swankit save decode save-definition.json save.eeprom --json
swankit save set save-definition.json save.eeprom --field 0 --value 1 --output edited.eeprom
swankit save fix save-definition.json damaged.eeprom --output repaired.eeprom --json

# Create and apply IPS patches
swankit patch create original.wsc edited.wsc --output mod.ips
swankit patch apply mod.ips original.wsc --output patched.wsc

# List and render soundtrack WAVs (33 auto-detected sound drivers)
swankit sound list --rom cartridge.wsc --json
swankit sound render --rom cartridge.wsc --track 0 --seconds 30 --fade-seconds 2 --channels 0,1,2,3 --out-wav track0.wav
swankit sound render-all --rom cartridge.wsc --out-dir soundtrack --seconds 30 --fade-seconds 2 --json
```

Asset replacement accepts the decoded representation for the mapped asset: PNG for images, `.txt` or `.strings.json` for text, or raw decoded bytes. Always keep each output ROM paired with its returned `--map-out` map so verified allocation capacity is preserved across compressed edits. See [asset maps and replacement](docs/asset-maps.md) for extent, capacity, and relocation rules.

## Rust library

Add the latest `swankit` release from [crates.io](https://crates.io/crates/swankit):

```sh
cargo add swankit
```

The Rust release includes the `swankit` product crate and its format support crates (`ws-rom`, `ws-compress`, `ws-gfx`, `ws-text`, `ws-sound`, `ws-patch`, `ws-assets`, `ws-discover`, plus `ws-save` and `ws-saves` under the default `saves` feature).

## Supported operations and limits

| Area | Capabilities | Limits |
| --- | --- | --- |
| **Saves** | Definition-driven decode, verification, stored-field edits, and transactional repair via Rust, CLI, and Python | Storage bounds and definition checks do not prove every game's menu ranges, unlock conditions, or active-record selection. Some definitions require explicit `--context` tables or companion images. |
| **Asset maps** | Verification, extraction, replacement, batch code mods, declared relocation, and reserved-capacity editing via Rust and CLI | Requires a map matching the exact ROM SHA-256 and size. Full map operations are not exposed by the Python bindings. |
| **Graphics, text, and sound** | Tile/palette/image decoding, PPU layer splitting, character-map/font extraction, bounded codecs, and 33 auto-detected sound drivers | Supported formats and supplied definitions only; engine-specific composite formats need separate maps or implementation. |
| **Format search** | Read-only ranked leads, bounded codec/layout probes, reference patterns, and resumable parallel manifest batches | Leads require reader/source/output validation; see [format search](docs/format-search.md). |
| **Discovery** | Evidence-driven candidate maps with verification (`swankit assets discover`) | Discovery is partial; captures alone do not establish original ROM storage or safe ownership. |
| **Patches and connections** | IPS/BPS patch operations, serial `link` relays, and WonderGate adapter/server tools | Connection and service support have documented interoperability limits. |

A successful save edit or checksum repair does not guarantee that a game will accept the value or select the edited record. Inspect decoded results, verification flags, and the complete byte diff before using an edited save.

## Documentation

- **User guides & references:** [CLI reference](docs/cli.md), [asset maps](docs/asset-maps.md), [save definitions](docs/save-definitions.md), [Python API](docs/python.md), [offline distribution](docs/distribution.md)
- **Format & protocol guides:** [text definitions](docs/text-definitions.md), [format search](docs/format-search.md), [asset discovery families](docs/asset-families.md), [table parameters](docs/table-parameters.md), [hardware rules](docs/hardware.md), [serial link](docs/link.md), [WonderGate protocol](docs/wondergate.md), [WonderGate title definitions](docs/wondergate-title-definitions.md)
- **JSON Schemas:** [universal asset map](docs/schemas/formatkit.asset-map.v1.schema.json), [legacy asset map](docs/asset-map.schema.json), [save definitions](docs/save-definition.schema.json)

## Development & contributing

Build the CLI from source with the pinned Rust 1.94.1 toolchain:

```sh
cargo build -p swankit-cli --locked
cargo run -p swankit-cli --locked -- info cartridge.wsc --json
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for workspace crate guides, CI and pre-commit privacy checks, containerized Python wheel builds, external corpus staging, and release packet assembly.

## License

Most workspace code is dual-licensed `MIT OR Apache-2.0`; see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE). Components containing the MIT-only adapter port, and packages linking those components, declare `MIT AND (MIT OR Apache-2.0)`. [NOTICE](NOTICE) identifies the port and preserves its attribution and license. Distributed binaries and wheels include these texts; each crate's manifest states its license expression.
