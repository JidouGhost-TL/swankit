//! `swankit assets`: per-ROM asset maps (docs/asset-maps.md).
mod output;
mod search;
pub use search::run as search_command;

use crate::{args::Args, io, png, png_read, Result};
use serde_json::json;
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use ws_assets::{
    export_strings_with_terminator, extract_with, is_strings_document, is_vertical_rom,
    parse_terminator_hex, replace_batch_with_code_mods, replace_with, rotate_cw_90,
    tile_usage_with, AssetMap, BatchOrder, BatchReplacement, BatchSpec, Charmaps, CodeMod,
    CodeModSpec, ExtractOptions, ExtractedFile, Kind, LoadedAssetMap, ReplaceInput, ReplaceOptions,
    Replacement,
};

pub const HELP: &str = "swankit assets: per-ROM asset maps (formatkit.asset-map.v1 / swankit-asset-map/1)
  assets search ROM [--config JSON] [--output JSON] [--json]
  assets search-corpus MANIFEST --output DIR [--config JSON] [--jobs N] [--resume] [--json]
  assets resolve-table ROM DEFINITION --output RECEIPT [--map-out MAP] [--force] [--json]
  assets export ROM --asset-map MAP -o OUTDIR [--upright] [--force] [--json]
  assets extract ROM MAP OUTDIR [--upright] [--force] [--json]
  assets strings ROM MAP --id ID [--terminator HEX] [--output FILE.strings.json] [--force] [--json]
  assets replace ROM MAP --id ID --from FILE -o PATCHED [--text-framing lf] [--ips PATCH] [--map-out MAP] [--allocate] [--upright] [--force] [--json]
  assets replace-batch ROM MAP --spec SPEC.json -o PATCHED [--ips PATCH] [--map-out MAP] [--allocate] [--upright] [--allow-overlap] [--force] [--json]
  assets tile-usage ROM MAP (--id TILEMAP_ID | --tilemap TILEMAP_ID) [--upright] [--json]
  assets verify ROM MAP [--json]
--from: .png (tiles/font sheet, tilemap or palette swatch as extracted), .txt (text in
the charmap's spelling), .strings.json (swankit.strings/1 record-level text patch),
.json (ws.data.schema edit/value JSON), or any other file
(decoded payload bytes). Replacement re-encodes with the asset's codec, writes
in place when it fits, relocates into declared free space only when every
reference is listed, and always recomputes the final two checksum bytes (minimum
ROM size: 64 KiB). Text export appends one framing LF. Default .txt import removes
one optional final LF, then one optional CR (even without LF). --text-framing lf
is for .txt replacement only: remove one optional final LF, preserve content CR
and LF. Without a final LF, this mode preserves the whole string. Text that breaks
its declared line limits (line_width, lines) is refused; --force writes it and
reports warnings (and overwrites existing output files). --allocate gives cells of
a shared tile that were edited differently new tiles from declared free tile
space and rewrites those tilemap cells. --upright rotates rendered tile, font,
sprite, tilemap, and screen PNGs 90 degrees CCW on extract (and 90 degrees CW on
replace) when the ROM header declares vertical orientation (no-op on horizontal ROMs).";

pub const REPLACE_BATCH_HELP: &str = "swankit assets replace-batch: apply asset replacements and code mods in one atomic pass
  assets replace-batch ROM MAP --spec SPEC.json -o PATCHED [--ips PATCH] [--map-out MAP] [--allocate] [--upright] [--allow-overlap] [--force] [--json]

SPEC.json schema:
  Array form:   [{\"id\": \"ASSET_ID\", \"input\": \"path/to/file.png\"}, ...]
  Wrapped form: {
    \"code_mods\": [
      {\"label\": \"nop_check\", \"offset\": \"0x1234\", \"bytes\": \"90 90\", \"expected\": \"74 05\"},
      {\"label\": \"hook\", \"patch\": \"path/to/hook.bps\"}
    ],
    \"replacements\": [{\"id\": \"ASSET_ID\", \"input\": \"path/to/file.png\"}],
    \"order\": \"code-mods-first\",
    \"allow_overlap\": false
  }

Replacement fields:
  id           Required asset ID from MAP.
  input        Required replacement file path (.png, .txt, .strings.json, .json, or raw payload).
               \"from\" is accepted as an alias for \"input\".
               Relative paths are checked against cwd first, then the directory of SPEC.json.
  upright      Optional bool; overrides the CLI --upright flag for this entry.
  text_framing Optional string (\"lf\"); preserves content CR/LF for .txt replacements.

Code mod fields (\"patches\" and \"hunks\" are accepted as aliases for \"code_mods\"; \"name\" for \"label\"):
  Raw hunk:    {\"label\"?, \"offset\": \"0x...\" | u64, \"bytes\": \"90 90\" | [u8], \"expected\"?: \"74 05\" | [u8]}
  Patch file:  {\"label\"?, \"patch\": \"path/to/mod.ips\" | \"path/to/mod.bps\"}

Applies code mods and replacements in deterministic order (default: code-mods-first),
rejects byte-range collisions between code mods and queued assets unless --allow-overlap
is passed, recomputes the WonderSwan footer checksum once, and writes PATCHED (plus
optional --ips and --map-out).";

pub const STRINGS_HELP: &str =
    "swankit assets strings: export delimited text asset records as swankit.strings/1 JSON
  assets strings ROM MAP --id ID [--terminator HEX] [--output FILE.strings.json] [--force] [--json]

Options:
  --id ID            Text asset ID in MAP.
  --terminator HEX   1- or 2-byte hexadecimal record terminator (default: 00; e.g. ff, ffff, 0xff).
  --output FILE      Write pretty-printed swankit.strings/1 JSON to FILE (alias: -o).
                     When omitted, prints the JSON document to stdout.
  --force            Overwrite an existing --output file.
  --json             With --output, emit a concise JSON receipt on stdout.

Pass the edited .strings.json file back into `assets replace --from FILE.strings.json`
or `assets replace-batch` to patch individual records:
  mode \"in-place\"   (default) Enforces per-record max_bytes, auto-pads shorter records
                    with \"nul\" (0x00) or \"space\" (0x20), preserves untouched records.
  mode \"sequential\" Reassembles records back-to-back with original NUL separators;
                    fits in-place or relocates via free_space + references_complete.
  mode \"repack\"     Packs variable-length records back-to-back and optionally rewrites
                    pointer_table {offset, width, endian, base} relative to placed base.";

pub const TILE_USAGE_HELP: &str =
    "swankit assets tile-usage: audit shared vs. unique tile references in a tilemap
  assets tile-usage ROM MAP (--id TILEMAP_ID | --tilemap TILEMAP_ID) [--upright] [--json]

Options:
  --id ID        Tilemap asset ID in MAP (alias: --tilemap ID).
  --upright      On vertical ROMs, rotate reported (col, row) coordinates 90 degrees CCW
                 to match --upright extracted PNGs (no-op on horizontal ROMs).
  --json         Emit structured JSON report.";

const MAX_ROM: usize = 64 * 1024 * 1024;

fn load(rom: &str, map_path: &str) -> Result<(Vec<u8>, AssetMap, Charmaps)> {
    let rom = io::read(rom, MAX_ROM)?;
    let map = AssetMap::from_json(&io::read(map_path, ws_assets::map::MAX_MAP_BYTES)?)?;
    let base: PathBuf = Path::new(map_path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let charmaps = Charmaps::load(&map, |name| {
        if Path::new(name).is_absolute() || name.split('/').any(|c| c == "..") {
            return Err(formatkit_core::Error::Malformed(format!(
                "charmap path {name:?} must be relative and stay beside the map"
            )));
        }
        let path = base.join(name);
        io::read(&path.to_string_lossy(), 8 * 1024 * 1024)
            .map_err(|e| formatkit_core::Error::Malformed(e.to_string()))
    })?;
    Ok((rom, map, charmaps))
}

fn input_paths(rom: &str, map_path: &str, map: &AssetMap) -> Vec<PathBuf> {
    let base = Path::new(map_path).parent().unwrap_or(Path::new("."));
    let mut inputs = vec![PathBuf::from(rom), PathBuf::from(map_path)];
    inputs.extend(
        map.charmaps
            .values()
            .filter_map(|source| source.file.as_ref())
            .map(|file| base.join(file)),
    );
    inputs
}

fn load_replace_input(path: &Path, text_framing: Option<&str>) -> Result<ReplaceInput> {
    let extension = path.extension().and_then(|e| e.to_str());
    if let Some(framing) = text_framing {
        if framing != "lf" {
            return Err("--text-framing must be lf".into());
        }
        if extension != Some("txt") {
            return Err("--text-framing lf requires a .txt replacement file".into());
        }
    }
    let raw = io::read(&path.to_string_lossy(), MAX_ROM)?;
    let input = match extension {
        Some("png") => ReplaceInput::Image(png_read::decode(&raw)?),
        Some("txt") => {
            let text = String::from_utf8(raw).map_err(|_| "text file is not UTF-8")?;
            let text = text.strip_suffix('\n').unwrap_or(&text);
            let text = if text_framing.is_some() {
                text
            } else {
                text.strip_suffix('\r').unwrap_or(text)
            };
            ReplaceInput::Text(text.to_owned())
        }
        Some("json") => {
            let val: serde_json::Value = serde_json::from_slice(&raw)
                .map_err(|e| format!("replacement JSON could not be parsed: {e}"))?;
            ReplaceInput::Json(val)
        }
        _ => {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) {
                if is_strings_document(&val) {
                    return Ok(ReplaceInput::Json(val));
                }
            }
            ReplaceInput::Bytes(raw)
        }
    };
    Ok(input)
}

pub(crate) fn run_extract(
    rom_path: &str,
    map_path: &str,
    out_dir: &str,
    upright: bool,
    force: bool,
    json_mode: bool,
) -> Result<()> {
    let (rom, map, charmaps) = load(rom_path, map_path)?;
    let out = Path::new(out_dir);
    std::fs::create_dir_all(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    let result = extract_with(&map, &charmaps, &rom, &ExtractOptions { upright })?;
    let mut files = Vec::new();
    for (name, file) in &result.files {
        let bytes = match file {
            ExtractedFile::Image(image) => png::encode(image)?,
            ExtractedFile::Bytes(bytes) => bytes.clone(),
        };
        files.push((out.join(name), bytes));
    }
    files.push((
        out.join("index.json"),
        serde_json::to_vec_pretty(&result.index)?,
    ));
    output::write(files, &input_paths(rom_path, map_path, &map), force)?;
    let summary = json!({
        "files": result.files.len(),
        "failures": result.failures,
        "upright_rotated": result.index["upright_rotated"],
    });
    if json_mode {
        println!("{summary}");
    } else {
        println!(
            "Extracted {} assets and {} screens into {} files ({} failures)",
            map.assets.len(),
            map.screens.len(),
            result.files.len() + 1,
            result.failures
        );
    }
    if result.failures > 0 {
        return Err(format!(
            "{} assets or screens failed; see index.json",
            result.failures
        )
        .into());
    }
    Ok(())
}

pub fn run(words: Vec<String>) -> Result<()> {
    if words.len() < 2 || matches!(words[1].as_str(), "--help" | "-h" | "help") {
        println!("{HELP}");
        return Ok(());
    }
    let words = words
        .into_iter()
        .map(|w| if w == "-o" { "--output".to_owned() } else { w })
        .collect();
    let mut a = Args::parse(words)?;
    let json_mode = a.flag("--json");
    let force = a.flag("--force");
    match a.positional[1].as_str() {
        "resolve-table" => {
            let receipt_path = a.require("--output")?;
            let map_path = a.value("--map-out");
            a.finish(4)?;
            let rom = io::read(&a.positional[2], MAX_ROM)?;
            let bytes = io::read(&a.positional[3], 1024 * 1024)?;
            let schema: serde_json::Value = serde_json::from_slice(&bytes)?;
            let (receipt, projection, message) =
                if schema["schema"] == ws_assets::fixed_table::SCHEMA {
                    let definition = serde_json::from_slice(&bytes)?;
                    let result = ws_assets::fixed_table::resolve(&rom, &definition)?;
                    let message = format!(
                        "{} table entries, {} uniform padding candidates",
                        result.entries.len(),
                        result.padding.len()
                    );
                    let projection = map_path.as_ref().map(|_| result.asset_map()).transpose()?;
                    let message = if json_mode {
                        serde_json::to_string(&result)?
                    } else {
                        message
                    };
                    (serde_json::to_vec_pretty(&result)?, projection, message)
                } else {
                    let definition = ws_assets::parameters::TableDefinition::from_json(&bytes)?;
                    let result = ws_assets::parameters::resolve(&rom, &definition)?;
                    let message = format!(
                        "{} source mapping: {} distinct slice(s)",
                        result.decision,
                        result.slices.len()
                    );
                    let projection = map_path.as_ref().map(|_| result.asset_map()).transpose()?;
                    let message = if json_mode {
                        serde_json::to_string(&result)?
                    } else {
                        message
                    };
                    (serde_json::to_vec_pretty(&result)?, projection, message)
                };
            let mut files = vec![(PathBuf::from(receipt_path), receipt)];
            if let (Some(path), Some(map)) = (map_path, projection) {
                files.push((PathBuf::from(path), map.to_json()?));
            }
            output::write(
                files,
                &[
                    PathBuf::from(&a.positional[2]),
                    PathBuf::from(&a.positional[3]),
                ],
                force,
            )?;
            println!("{message}");
            Ok(())
        }
        "export" => {
            let map_path = a.require("--asset-map")?;
            let out_dir = a.require("--output")?;
            let upright = a.flag("--upright");
            a.finish(3)?;
            run_extract(
                &a.positional[2],
                &map_path,
                &out_dir,
                upright,
                force,
                json_mode,
            )
        }
        "extract" => {
            let upright = a.flag("--upright");
            a.finish(5)?;
            run_extract(
                &a.positional[2],
                &a.positional[3],
                &a.positional[4],
                upright,
                force,
                json_mode,
            )
        }
        "strings" => {
            let id = a.require("--id")?;
            let out_path = a.value("--output");
            let terminator_hex = a.value("--terminator");
            a.finish(4)?;
            let terminator = match terminator_hex.as_deref() {
                Some(hex) => parse_terminator_hex(hex)?,
                None => vec![0x00],
            };
            let (rom, map, charmaps) = load(&a.positional[2], &a.positional[3])?;
            let doc = export_strings_with_terminator(&rom, &map, &charmaps, &id, &terminator)?;
            let pretty = serde_json::to_string_pretty(&doc)?;
            let mut stdout = std::io::stdout().lock();
            if let Some(path) = out_path {
                let target = PathBuf::from(&path);
                if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create {}: {e}", parent.display()))?;
                }
                let mut bytes = pretty.into_bytes();
                bytes.push(b'\n');
                output::write(
                    vec![(target, bytes)],
                    &input_paths(&a.positional[2], &a.positional[3], &map),
                    force,
                )?;
                if json_mode {
                    let receipt = json!({
                        "schema": doc.schema,
                        "asset_id": doc.asset_id,
                        "output": path,
                        "records": doc.records.len(),
                    });
                    writeln!(stdout, "{}", serde_json::to_string_pretty(&receipt)?)
                        .map_err(crate::map_stdout_err)?;
                } else {
                    writeln!(
                        stdout,
                        "Wrote {} string records for {} to {path}",
                        doc.records.len(),
                        id
                    )
                    .map_err(crate::map_stdout_err)?;
                }
            } else {
                writeln!(stdout, "{pretty}").map_err(crate::map_stdout_err)?;
            }
            Ok(())
        }
        "replace" => {
            let id = a.require("--id")?;
            let from = a.require("--from")?;
            let output = a.require("--output")?;
            let ips = a.value("--ips");
            let map_out = a.value("--map-out");
            let allocate = a.flag("--allocate");
            let upright = a.flag("--upright");
            let text_framing = a.value("--text-framing");
            a.finish(4)?;
            let mut input = load_replace_input(Path::new(&from), text_framing.as_deref())?;
            let (rom, map, charmaps) = load(&a.positional[2], &a.positional[3])?;
            if upright && is_vertical_rom(&rom) {
                let asset = map.asset(&id)?;
                if asset.kind != Kind::Palette {
                    if let ReplaceInput::Image(img) = input {
                        input = ReplaceInput::Image(rotate_cw_90(&img)?);
                    }
                }
            }
            let options = ReplaceOptions { force, allocate };
            let outcome =
                replace_with(&map, &charmaps, &rom, &Replacement { id, input }, &options)?;
            let mut files = Vec::new();
            if let Some(path) = &ips {
                files.push((
                    PathBuf::from(path),
                    swankit::patch::create(&rom, &outcome.rom)?,
                ));
            }
            if let Some(path) = &map_out {
                files.push((PathBuf::from(path), outcome.map.to_json()?));
            }
            files.insert(0, (PathBuf::from(&output), outcome.rom));
            let mut inputs = input_paths(&a.positional[2], &a.positional[3], &map);
            inputs.push(PathBuf::from(&from));
            output::write(files, &inputs, force)?;
            let summary = json!({
                "output": output, "ips": ips, "map": map_out,
                "actions": outcome.actions, "approximated_pixels": outcome.approximated_pixels,
                "warnings": outcome.warnings,
                "sha256": outcome.map.rom.sha256,
            });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                for action in &outcome.actions {
                    println!("{action}");
                }
                for warning in &outcome.warnings {
                    println!("warning: {warning}");
                }
                if outcome.approximated_pixels > 0 {
                    println!(
                        "{} pixels used the nearest palette colour",
                        outcome.approximated_pixels
                    );
                }
                println!("Wrote {output}");
            }
            Ok(())
        }
        "replace-batch" => {
            let spec_path = a.require("--spec")?;
            let output = a.require("--output")?;
            let ips = a.value("--ips");
            let map_out = a.value("--map-out");
            let allocate = a.flag("--allocate");
            let upright = a.flag("--upright");
            let allow_overlap_flag = a.flag("--allow-overlap");
            a.finish(4)?;
            let spec_bytes = io::read(&spec_path, ws_assets::map::MAX_MAP_BYTES)?;
            let spec: BatchSpec = serde_json::from_slice(&spec_bytes)
                .map_err(|e| format!("replace-batch spec could not be parsed: {e}"))?;
            let (spec_entries, spec_code_mods, order, spec_allow_overlap) = match spec {
                BatchSpec::List(list) => (list, Vec::new(), BatchOrder::CodeModsFirst, false),
                BatchSpec::Wrapped {
                    replacements,
                    code_mods,
                    order,
                    allow_overlap,
                } => (replacements, code_mods, order, allow_overlap),
            };
            let allow_overlap = allow_overlap_flag || spec_allow_overlap;
            let spec_dir = Path::new(&spec_path)
                .parent()
                .unwrap_or_else(|| Path::new("."));
            let (rom, map, charmaps) = load(&a.positional[2], &a.positional[3])?;
            let mut batch = Vec::with_capacity(spec_entries.len());
            let mut code_mods = Vec::with_capacity(spec_code_mods.len());
            let mut inputs = input_paths(&a.positional[2], &a.positional[3], &map);
            inputs.push(PathBuf::from(&spec_path));
            for (idx, cm) in spec_code_mods.into_iter().enumerate() {
                match cm {
                    CodeModSpec::Raw {
                        label,
                        offset,
                        bytes,
                        expected,
                    } => {
                        let offset = offset.usize()?;
                        code_mods.push(CodeMod::Raw {
                            label: label.unwrap_or_else(|| format!("code_mod[{idx}]")),
                            offset,
                            bytes,
                            expected,
                        });
                    }
                    CodeModSpec::Patch { label, patch } => {
                        let raw_path = Path::new(&patch);
                        let resolved = if raw_path.is_absolute() || raw_path.exists() {
                            raw_path.to_path_buf()
                        } else {
                            spec_dir.join(raw_path)
                        };
                        let patch_bytes = io::read(&resolved.to_string_lossy(), MAX_ROM)?;
                        inputs.push(resolved);
                        code_mods.push(CodeMod::Patch {
                            label: label.unwrap_or_else(|| patch.clone()),
                            patch_bytes,
                        });
                    }
                }
            }
            for entry in spec_entries {
                let raw_path = Path::new(&entry.input);
                let resolved = if raw_path.is_absolute() || raw_path.exists() {
                    raw_path.to_path_buf()
                } else {
                    spec_dir.join(raw_path)
                };
                let input = load_replace_input(&resolved, entry.text_framing.as_deref())?;
                inputs.push(resolved);
                batch.push(BatchReplacement {
                    id: entry.id,
                    input,
                    upright: entry.upright.unwrap_or(upright),
                });
            }
            let options = ReplaceOptions { force, allocate };
            let outcome = replace_batch_with_code_mods(
                &map,
                &charmaps,
                &rom,
                &batch,
                &code_mods,
                order,
                allow_overlap,
                &options,
            )?;
            let mut files = Vec::new();
            if let Some(path) = &ips {
                files.push((
                    PathBuf::from(path),
                    swankit::patch::create(&rom, &outcome.rom)?,
                ));
            }
            if let Some(path) = &map_out {
                files.push((PathBuf::from(path), outcome.map.to_json()?));
            }
            files.insert(0, (PathBuf::from(&output), outcome.rom));
            output::write(files, &inputs, force)?;
            let summary = json!({
                "output": output,
                "ips": ips,
                "map": map_out,
                "checksum": format!("0x{:04x}", outcome.checksum),
                "checksum_u16": outcome.checksum,
                "sha256": outcome.map.rom.sha256,
                "replaced": outcome.entries.len(),
                "approximated_pixels": outcome.approximated_pixels,
                "code_mods_applied": outcome.code_mods_applied,
                "replacements": outcome.entries,
                "entries": outcome.entries,
                "warnings": outcome.warnings,
            });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                for cm in &outcome.code_mods_applied {
                    println!(
                        "code_mod {} ({}): {} bytes written",
                        cm.label, cm.kind, cm.bytes_written
                    );
                }
                for entry in &outcome.entries {
                    let sign = if entry.delta_bytes > 0 { "+" } else { "" };
                    println!(
                        "{}: {} -> {} bytes (delta {sign}{}, {} approximated pixels)",
                        entry.id,
                        entry.old_bytes,
                        entry.new_bytes,
                        entry.delta_bytes,
                        entry.approximated_pixels
                    );
                }
                for warning in &outcome.warnings {
                    println!("warning: {warning}");
                }
                println!("footer checksum {:#06x}", outcome.checksum);
                println!("Wrote {output}");
            }
            Ok(())
        }
        "tile-usage" => {
            let id_flag = a.value("--id");
            let tilemap_flag = a.value("--tilemap");
            let upright = a.flag("--upright");
            let id = match (id_flag, tilemap_flag) {
                (Some(id), None) | (None, Some(id)) => id,
                (Some(_), Some(_)) => {
                    return Err("pass either --id or --tilemap, not both".into());
                }
                (None, None) => return Err("required option: --id".into()),
            };
            a.finish(4)?;
            let (rom, map, charmaps) = load(&a.positional[2], &a.positional[3])?;
            let report = tile_usage_with(&map, &charmaps, &rom, &id, upright)?;
            let mut stdout = std::io::stdout().lock();
            if json_mode {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)
                    .map_err(crate::map_stdout_err)?;
            } else {
                writeln!(
                    stdout,
                    "{}: {}x{} ({} cells, {} distinct tiles: {} shared, {} unique)",
                    report.id,
                    report.width,
                    report.height,
                    report.total_cells,
                    report.distinct_tiles,
                    report.shared_count,
                    report.unique_count
                )
                .map_err(crate::map_stdout_err)?;
                if !report.shared_tiles.is_empty() {
                    writeln!(stdout, "Shared tiles (refcount > 1):")
                        .map_err(crate::map_stdout_err)?;
                    for e in &report.shared_tiles {
                        let shown: Vec<String> = e
                            .cells
                            .iter()
                            .take(16)
                            .map(|c| format!("({},{})", c.col, c.row))
                            .collect();
                        let more = if e.cells.len() > 16 {
                            format!(" ... (+{} more)", e.cells.len() - 16)
                        } else {
                            String::new()
                        };
                        writeln!(
                            stdout,
                            "  tile {:#06x} ({}): {} cells [{}{more}]",
                            e.tile,
                            e.tile,
                            e.count,
                            shown.join(", ")
                        )
                        .map_err(crate::map_stdout_err)?;
                    }
                }
                if !report.unique_tiles.is_empty() {
                    writeln!(stdout, "Unique tiles (refcount == 1):")
                        .map_err(crate::map_stdout_err)?;
                    for e in &report.unique_tiles {
                        let c = e.cells[0];
                        writeln!(
                            stdout,
                            "  tile {:#06x} ({}): ({},{})",
                            e.tile, e.tile, c.col, c.row
                        )
                        .map_err(crate::map_stdout_err)?;
                    }
                }
            }
            Ok(())
        }
        "verify" => {
            a.finish(4)?;
            let rom = io::read(&a.positional[2], MAX_ROM)?;
            let map_bytes = io::read(&a.positional[3], ws_assets::map::MAX_MAP_BYTES)?;
            let loaded = LoadedAssetMap::from_json(&map_bytes)?;
            let map = loaded.to_asset_map()?;
            let base: PathBuf = Path::new(&a.positional[3])
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let charmaps = Charmaps::load(&map, |name| {
                if Path::new(name).is_absolute() || name.split('/').any(|c| c == "..") {
                    return Err(formatkit_core::Error::Malformed(format!(
                        "charmap path {name:?} must be relative and stay beside the map"
                    )));
                }
                let path = base.join(name);
                io::read(&path.to_string_lossy(), 8 * 1024 * 1024)
                    .map_err(|e| formatkit_core::Error::Malformed(e.to_string()))
            })?;
            let report = loaded.verify(&charmaps, &rom)?;
            if json_mode {
                let mut value = serde_json::to_value(&report)?;
                value["coverage"] = json!(report.coverage());
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!(
                    "{} assets, {} references; mapped {} of {} bytes ({:.2}%), {} free bytes declared",
                    report.assets,
                    report.references,
                    report.mapped_bytes,
                    report.rom_bytes,
                    report.coverage() * 100.0,
                    report.free_bytes
                );
                for (kind, (bytes, count)) in &report.by_kind {
                    println!("  {kind}: {count} assets, {bytes} stored bytes");
                }
                for (level, bytes) in &report.by_confidence {
                    println!("  confidence {level}: {bytes} bytes");
                }
                for f in &report.errors {
                    println!("ERROR {}: {}", f.id, f.message);
                }
            }
            if !report.ok() {
                return Err(format!("{} verification errors", report.errors.len()).into());
            }
            Ok(())
        }
        other => Err(format!("unknown assets action {other:?}; see swankit assets --help").into()),
    }
}
