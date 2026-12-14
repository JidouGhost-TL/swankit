# Offline distribution

An offline release packet bundles the prebuilt `swankit` CLI, the Python 3.11+ Linux x86-64 wheel, documentation, JSON schemas, license notices (`third-party-licenses/`), and integrity manifests (`SHA256SUMS`, `BUILD-SOURCE.json`) so you can install and verify `swankit` without a Rust compiler or network access. No ROMs, save images, or per-ROM asset maps are included.

## Download and contents

Download the latest offline packet or individual archives from [GitHub Releases](https://github.com/JidouGhost-TL/swankit/releases). Releases provide CLI archives for Linux x86-64, Windows x86-64, macOS Apple Silicon, and macOS Intel, plus a Linux x86-64 `abi3` wheel for Python 3.11+.

- **`OFFLINE.md`**: Exact archive and wheel filenames for that release.
- **Linux CLI archive**: `swankit` executable, user and crate guides, examples, JSON schemas, and license notices.
- **Windows and macOS CLI archives**: `swankit` executable and license notices.
- **Python wheel**: `swankit` Python package, type stubs, and license notices.
- **`SHA256SUMS` and `BUILD-SOURCE.json`**: Checksums for every packet file and source/ELF audit metadata.

The main `swankit` executable is included in every CLI archive; `wg-adapter` and `wg-decode` are also available as standalone source-build binaries (and as `swankit wg-adapter` / `swankit wg-decode` subcommands).

## Platform notes

- **Linux x86-64 CLI and wheel**: Require glibc 2.34 or newer according to their ELF versioned-symbol requirements (`BUILD-SOURCE.json` audits the CLI and Python extension separately). Symbol requirements establish a lower bound, not execution on the oldest runtime; the wheel is exercised on Python 3.11 and glibc 2.36.
- **Serial `link` relay**: Uses Unix endpoints; direct serial-device endpoints require Linux.
- **Windows**: Run `swankit.exe wg-server` to start the [WonderGate network service](cli.md#wondergate-server).

## Install and verify

1. Verify packet checksums before extracting:

   ```sh
   sha256sum -c SHA256SUMS
   ```

2. Extract the CLI archive and run the executable directly (`./swankit --version` on Linux/macOS, or `.\swankit.exe --version` in Windows PowerShell).
3. Install the Linux x86-64 Python wheel into your environment without network access or a Rust compiler:

   ```sh
   python3 -m pip install --no-index --no-deps ./swankit-*.whl
   ```

   Core tile decoding returns RGBA bytes with no extra dependencies. The optional `swankit.to_pil` helper requires a separately installed Pillow package.

## A synthetic first operation

The following commands create caller-owned synthetic bytes. Set `SWANKIT` to the extracted executable's path and use a new output directory:

```sh
python3 -c 'from pathlib import Path; Path("tile.bin").write_bytes(bytes([128, 0]) * 8)'
"$SWANKIT" tiles --help
"$SWANKIT" tiles tile.bin --format 2bpp --length 16 --columns 1 --output tile.png
python3 -c 'import swankit; image = swankit.tiles(bytes(16), "2bpp", columns=1); print(image.width, image.height, len(image.rgba))'
```

The CLI creates an 8×8 PNG with a gray left column on white; the Python example prints `8 8 256` for a white tile. Keep originals when editing your own data. See [CLI reference](cli.md), [save definitions](save-definitions.md), [asset maps](asset-maps.md), and [Python API](python.md) for required inputs and limits.

## Rebuilding packets and license inventory

For maintainer instructions on rebuilding release packets with `tools/package-release.py` and auditing `third-party-licenses/`, see [CONTRIBUTING.md](../CONTRIBUTING.md) and [release maintenance](release.md).
