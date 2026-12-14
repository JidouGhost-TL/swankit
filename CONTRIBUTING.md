# Contributing

This guide covers development setup, repository policy, CI gates, external corpus staging, container wheel builds, and offline release packet assembly.

## Toolchain and licensing

This workspace uses Rust 1.94.1, edition 2021, and resolver 2 (with `rustfmt` and `clippy`).

- Contributions are licensed `MIT OR Apache-2.0` unless an existing MIT-only port requires `MIT`; packages containing or linking those ports declare `MIT AND (MIT OR Apache-2.0)`.
- The crates.io release includes the approved library set. Other workspace members inherit the default unpublished policy. Pushing and publishing require explicit release approval.
- Use the repo-local identity and stage explicit paths; omit authorship trailers.

## Architecture and repository boundaries

- `swankit` owns WonderSwan grammars, identity declarations, and hardware policy.
- Formatkit owns reusable mechanisms. Reuse its checked readers and layout fields. Propose a mechanism upstream separately only when independent consumers justify it; never modify a sibling Formatkit workspace from this work.
- Formatkit packages are resolved from crates.io at the pinned version in `Cargo.lock`. Ordinary builds, wheel creation, and synthetic CI do not require a sibling checkout. Any local dependency override must remain outside release qualification; release builds use registry dependencies.
- Use cited hardware documents and synthetic fixtures. Mesen, MiSTer, ares, StoicGoose, and ARMV30MZ are behavior references only, never implementation sources.
- Keep title names in game crates or external corpus specs. No ROMs, save images, corpus files, machine paths, personal usernames, non-repository emails, or assistant product identifiers may enter the Git index.

For new crates: add an owner crate under `crates/`, inherit workspace metadata including `publish`, and add its workspace member explicitly. Depend on the individual pinned Formatkit packages. Declare catalog identities in their owner crate and compose descriptors in the product crate. Keep corpus handlers dev-only and expectations outside Git.

## Local setup and CI gates

Enable the pre-commit privacy hook before making commits:

```sh
git config core.hooksPath .githooks
python3 tools/check-private.py
SWANKIT_PYTHON_ARTIFACTS="$ARTIFACT_DIR" tools/ci.sh
```

- The pre-commit hook audits indexed blobs; `tools/ci.sh` also audits working files. Review contents semantically — pattern checks cannot detect every title name or secret.
- Tests use synthetic byte arrays. Set `SWANKIT_PROGRESS_LOG` to an external job log for workflow phase records.
- `tools/ci.sh` delegates host invocations to the pinned Python container. It runs `rustfmt`, `clippy`, no-default-features compilation, the CLI without saves, synthetic CLI smoke tests (including independent PNG verification), and installed-wheel tests. The same wheel is used for Python corpus checks.
- Artifact directories stay external, and staged symlinks/reference files are mounted read-only.
- Interop bootstrap mode is forbidden during CI and required corpus validation.

## Workspace crates

| Crate | Responsibility | Guide |
| --- | --- | --- |
| `ws-rom` | Cartridge metadata, checksums, and banked ROM address mapping | [crates/ws-rom/README.md](crates/ws-rom/README.md) |
| `ws-compress` | Bounded compression streams with deterministic encoders | [crates/ws-compress/README.md](crates/ws-compress/README.md) |
| `ws-gfx` | Tiles, palettes, tilemaps, sprites, and display snapshot rendering | [crates/ws-gfx/README.md](crates/ws-gfx/README.md) |
| `ws-text` | Data-defined character maps, checked text tables, encoding, and glyph extraction | [crates/ws-text/README.md](crates/ws-text/README.md) |
| `ws-sound` | Wave RAM decoding, sound registers/noise policy, 33 auto-detected sound drivers, and 24 kHz PCM rendering | [crates/ws-sound/README.md](crates/ws-sound/README.md) |
| `ws-patch` | IPS and BPS patch parsing, validation, application, and creation | [crates/ws-patch/README.md](crates/ws-patch/README.md) |
| `ws-save` | Save media, internal EEPROM owner profiles, and parameterized checksums | [crates/ws-save/README.md](crates/ws-save/README.md) |
| `ws-saves` | Per-game JSON save definitions for decoding, edits, verification, and repair | [crates/ws-saves/README.md](crates/ws-saves/README.md) |
| `ws-assets` | Per-ROM asset maps, extraction, replacement, relocation, and format search | [docs/asset-maps.md](docs/asset-maps.md) |
| `ws-wondergate` | WonderGate adapter request/reply core, framing, profiles, and INI config | [crates/ws-wondergate/README.md](crates/ws-wondergate/README.md) |
| `ws-wondergate-server` | Bounded HTTP and BPL/charge services, journal, and title definitions | [crates/ws-wondergate-server/README.md](crates/ws-wondergate-server/README.md) |
| `ws-link` | Serial byte-stream relay (TCP, stdio, shell helpers, raw devices, WonderGate) | [crates/ws-link/README.md](crates/ws-link/README.md) |
| `swankit` | Product crate composing owner declarations into a validated catalog and typed APIs | [crates/swankit/README.md](crates/swankit/README.md) |
| `swankit-ffi` | Experimental C ABI and JSON-lines Java interop boundary | [crates/swankit-ffi/README.md](crates/swankit-ffi/README.md) |

See [hardware rules](docs/hardware.md) for the hardware specifications that govern these crates.

## Python container builds and synthetic tests

`tools/python-container.sh` builds and tests the Python 3.11+ `abi3` wheel inside a container using the pinned Rust 1.94.1 base image. Python development headers, `maturin`, `pytest`, and `Pillow` are installed inside the container by `tools/python.Dockerfile`; no host package or toolchain installation is needed.

```sh
SWANKIT_PYTHON_ARTIFACTS="$ARTIFACT_DIR" tools/python-container.sh
```

- Choose an external artifact directory (`SWANKIT_PYTHON_ARTIFACTS`).
- The command builds a release wheel, installs it inside an ephemeral container directory, and runs synthetic `pytest` cases against that installed wheel. It uses one Cargo job and a 4 GiB container memory bound.
- Formatkit is mounted read-only from the sibling checkout or `FORMATKIT_DIR`.
- If full Rust gates need formatting/lint components absent from the base image, set `SWANKIT_RUST_TOOLCHAIN_DIR` to an existing complete 1.94.1 toolchain to mount read-only; do not install a replacement toolchain.
- `tools/ci.sh` invokes this container with `--ci` or `--ci-corpus` and includes the wheel tests in its required gates. Corpus workers import the freshly tested wheel; host wheel installation is unnecessary.
- The wheel includes `__init__.pyi` and `py.typed`. Only the Linux x86-64 wheel is validated here; `abi3` compatibility does not establish other-platform testing. Maturin configuration follows its [mixed package layout](https://www.maturin.rs/project_layout.html) and PyO3's [stable ABI guidance](https://pyo3.rs/v0.27.2/building-and-distribution.html).

## External corpus staging and parity validation

Corpus staging, golden specs, population counts, and golden hashes always stay outside Git. The safe corpus runner is supplied separately by a sibling Formatkit checkout or `FORMATKIT_DIR`; the workspace libraries remain pinned registry dependencies.

Set `FORMATKIT_CORPUS_DIR` only for an explicit safe corpus run. `tools/ci.sh --corpus` runs synthetic gates first, then invokes the serialized safe runner in release mode. It refuses corpus write mode.

```sh
python3 tools/stage-corpus.py --titles "$TITLES_DIR" --output "$STAGING_DIR"
SWANKIT_PYTHON_ARTIFACTS="$ARTIFACT_DIR" FORMATKIT_CORPUS_DIR="$STAGING_DIR" tools/ci.sh --corpus
```

`tools/stage-corpus.py` creates symlinks and frozen JSON expectations from existing facts, plus independently computed SHA-256 digests and an explicit correction ledger. It refuses to overwrite existing staging, and source ROMs and facts remain read-only.

If the container daemon cannot traverse private descendants on shared storage during containerized corpus runs, set `SWANKIT_CORPUS_DATA_ROOTS` to colon-separated enclosing directories that the daemon can mount. These roots replace discovered descendant binds and are mounted read-only.

### Corpus enrollment flags

All enrollment commands preserve existing frozen specs and refuse to overwrite an existing namespace:

- **Codecs:** `tools/stage-corpus.py --codec-manifest "$ORACLE_MANIFEST" --output "$STAGING_DIR"` — writes Formatkit codec pairs and frozen JSON digests from an independently produced manifest (raw/stored/reference-encoded paths, hashes, consumed extents, evidence, and slot-fit policy).
- **Graphics:** `tools/stage-corpus.py --gfx-manifest "$GFX_MANIFEST" --output "$STAGING_DIR"` — adds a `ws-gfx` spec directory with independent Java expectations, source paths, and oracle provenance.
- **Text:** `tools/stage-corpus.py --text-manifest "$TEXT_MANIFEST" --output "$STAGING_DIR"` (and `--text-manifest "$EXTRA_MANIFEST" --text-spec-dir ws-text-extra` for pointer-table references and partial-dump diagnostics) — checks source and oracle hashes before enrollment.
- **Sound:** `tools/stage-corpus.py --sound-manifest "$SOUND_MANIFEST" --output "$STAGING_DIR"` (plus `--sound-spec-dir` for `ws-sound-extra` and `ws-sound-captures`).
- **Patches:** `tools/stage-corpus.py --patch-manifest "$PATCH_MANIFEST" --output "$STAGING_DIR"` — enrolls independent patch/base/target evidence into `ws-patch`.
- **Product CLI (detection & saves):** `tools/stage-corpus.py --product-detection --output "$STAGING_DIR"` and `--product-saves` — reuses existing frozen owner facts and hashes, verifying source hashes first.
- **Python bindings parity:** `tools/stage-corpus.py --python-bindings --output "$STAGING_DIR"` — creates a `swankit-python` namespace from frozen product detection, natural-save, and codec specs without deriving new golden values from the binding. The Rust corpus harness uses Formatkit `run_dir` and a persistent Python worker against the installed wheel, checking cartridge facts, detection, codecs, consumed extents, deterministic encoding, and natural-save decode/verify/repair. Run with the installed wheel on `PYTHONPATH`, explicit `FORMATKIT_CORPUS_DIR` and `FORMATKIT_CORPUS_REQUIRED=1`, and the shared lock directory mounted at `XDG_RUNTIME_DIR` with the invoking user's UID (exit `75` means the lock is busy: wait and retry). Ordinary CI and `pytest` runs must have all corpus variables unset.
- **Java interop:** `tools/stage-corpus.py --interop-manifest "$INTEROP_MANIFEST" --output "$STAGING_DIR"` — enrolls independent Java vectors for `swankit-ffi`.
- **WonderGate adapter:** `tools/stage-corpus.py --wondergate-manifest "$ORACLE_MANIFEST" --output "$STAGING_DIR"` — enrolls independent serial captures and ordered TCP peers (`ws-wondergate-adapter`), verifying full response bytes at three input chunk sizes, exact peer requests, and connection closure. See [adapter manifest guide](docs/wondergate-adapter-manifest.md).
- **Asset discovery:** `tools/stage-corpus.py --discovery-manifest "$MANIFEST" --output "$STAGING_DIR"` — enrolls frozen discovery drafts and independent emulator outputs. See [asset families](docs/asset-families.md).

## Rebuilding offline release packets

Maintainers assemble offline release packets in the pinned build container after building and checking the CLI and wheel from the intended source checkout:

```sh
python3 tools/package-release.py --cli "$CLI" --wheel "$WHEEL" \
  --output "$NEW_PACKET_DIR" --source-commit "$FULL_SOURCE_COMMIT"
```

- The output must be a new directory outside the checkout.
- `tools/package-release.py` verifies package versions, Linux ELF architecture, GLIBC symbol requirements, wheel `RECORD` and legal texts, and local guide links before writing.
- It records the full source commit, working-tree status, and source-file/artifact SHA-256 values in `BUILD-SOURCE.json`. A dirty source tree is reported explicitly; hashes bind its actual contents and do not claim a clean or reproducible build.
- `SHA256SUMS` covers every packet file except itself. The tool assembles existing artifacts; it does not build, download, or publish them.
- Release packets include `third-party-licenses/`: declared license metadata, published package checksums, and preserved upstream license/copyright texts for the entire resolved Cargo package inventory (conservatively including build, development, and target-specific packages). The wheel carries the same evidence under its distribution license directory, generated before the wheel is built and tested. When a `formatkit-patch` archive omits its workspace notices, the inventory records the matching `formatkit-core` archive and upstream source commit that supply those notices; packaging refuses missing, changed, or mismatched notice files.
- Review `BUILD-SOURCE.json` and run packet-only smoke checks before handing a packet to another user. See [release maintenance](docs/release.md) for the full release workflow.
