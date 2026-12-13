#![forbid(unsafe_code)]
mod args;
mod assets;
mod contract;
mod discover;
mod io;
#[cfg(unix)]
mod link;
#[cfg(not(unix))]
mod link {
    use super::{Args, Result};

    pub const HELP: &str = "The link relay requires a Unix system.";

    pub fn run(_: &mut Args) -> Result<()> {
        Err(HELP.into())
    }
}
mod map;
mod png;
mod png_read;
mod ppu;
#[cfg(feature = "saves")]
mod save;
mod sound;
mod wg_server;
use args::Args;
use serde_json::{json, Value};
use std::{env, io::Write, path::Path};
use swankit::{extract, gfx, patch, text, Toolkit};
use swankit_cli::wg;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX_FILE: usize = 64 * 1024 * 1024;
const HELP: &str = "swankit: WonderSwan format tools
  --version, -V [--json] (show package version or build identity JSON)
  capabilities [--json]
  info ROM [--json]
  checksum ROM [--fix] [--output ROM] [--force] [--json]
  detect FILE... [--json]
  tiles FILE --format 2bpp|4bpp-planar|4bpp-packed --offset N --length N --output PNG
  tiles SNAPSHOT --snapshot [--color] [--profile hardware|java] [--line-ports FILE] --output PNG
  ppu split --ram RAM_BIN --ports PORTS_BIN -o OUT_DIR [--force] [--json]
  extract text ROM --def JSON_OR_ID --table NAME [--output JSON] [--json]
  extract font ROM --def JSON_OR_ID --font NAME --output PNG [--columns N]
  extract sound FILE --def JSON [--output JSON] [--json]
  extract codec FILE --def JSON --output FILE [--json]
  sound list --rom ROM [--json]
  sound render --rom ROM --track N [--seconds F] [--fade-seconds F] [--channels 0,1,2,3] --out-wav WAV [--force] [--json]
  sound render-all --rom ROM --out-dir DIR [--seconds 30] [--fade-seconds 2] [--channels 0,1,2,3] [--force] [--json]
  sound sdk-discover --rom ROM [--out-json JSON] [--force] [--json]
  sound sdk-render --rom ROM (--link LINK.json | --auto-link) --song N --ticks N --out-json JSON [--out-wav WAV] [--out-events FILE] [--reload-mode next-period|immediate] [--tracks N] [--initial-phase N] [--force] [--json]
  sound cell-render --rom ROM --link LINK.json --song N --ticks N --out-json JSON [--out-wav WAV] [--out-events FILE] [--reload-mode next-period|immediate] [--force] [--json]
  save decode DEF_OR_AUTO SAVE [--context JSON] [--json]
  save set DEF_OR_AUTO SAVE --field INDEX --value JSON --output SAVE [--all-copies] [--skip-validation] [--no-repair] [--context JSON] [--json]
  save fix DEF_OR_AUTO SAVE --output SAVE [--context JSON] [--json]
  patch apply PATCH BASE --output FILE [--overlap reject|last-write-wins] [--growth reject|zero-fill] [--json]
  patch create BASE TARGET --output PATCH [--format ips|bps] [--json]
  map verify ROM MAP [--json]
  map markdown MAP
  assets search|search-corpus|discover|resolve-table|export|extract|replace|verify|replace-batch|tile-usage|strings ... (see swankit assets --help)
Options: --json where listed; output-writing commands accept --force to replace files.
Integers accept decimal or 0x hexadecimal.
For save set, the input must already hold a usable record under the definition.
--no-repair disables repair while keeping validation enabled.
--skip-validation bypasses field constraints and post-edit usability only;
input usability, storage bounds and byte representation checks remain active.
Experimental: interop --json [--server] (versioned JSON-lines requests on stdin).
  wg-server --data DIR --wire DIR [--bind IP] [--http-port N] [--bpl-port N]
            [--clock system|fixed:YYYYMMDDhhmmss] [--seed N]
The server loads bundled shared services and validated title definitions.
  wg-adapter [CONFIG.ini | ASDF] [--config CONFIG.ini] [--tap FILE] [--net tcp]
  wg-decode SERIAL.log [--header len16be|zero-then-len8]
The same commands are available as stand-alone wg-adapter and wg-decode binaries.
  link ENDPOINT_A ENDPOINT_B (Unix) [--log FILE.tsv] [--latency-ms N] [--jitter-ms N --seed S] [--baud B]
Endpoints: tcp:HOST:PORT, listen:[HOST:]PORT (default 127.0.0.1), stdio,
           exec:COMMAND, device:PATH, wondergate[:CONFIG.ini].
Raw data bytes only; no speed or timing. --baud applies only to devices.
See swankit link --help and docs/link.md for details.
See docs/cli.md for definition schemas and bounds.";

#[derive(Debug)]
struct CodecRefusal {
    reason: &'static str,
    message: String,
}
impl std::fmt::Display for CodecRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for CodecRefusal {}
fn codec_refusal(
    reason: &'static str,
    error: impl std::fmt::Display,
) -> Box<dyn std::error::Error> {
    Box::new(CodecRefusal {
        reason,
        message: error.to_string(),
    })
}
#[derive(Debug)]
pub(crate) struct StdoutBrokenPipe;
impl std::fmt::Display for StdoutBrokenPipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("broken pipe")
    }
}
impl std::error::Error for StdoutBrokenPipe {}

pub(crate) fn map_stdout_err(err: std::io::Error) -> Box<dyn std::error::Error> {
    if err.kind() == std::io::ErrorKind::BrokenPipe {
        Box::new(StdoutBrokenPipe)
    } else {
        Box::new(err)
    }
}

fn emit(
    value: &Value,
    plain: &str,
    json_mode: bool,
    output: Option<&str>,
    force: bool,
) -> Result<()> {
    if let Some(path) = output {
        io::write(path, &serde_json::to_vec_pretty(value)?, force)?;
    } else if json_mode {
        writeln!(
            std::io::stdout(),
            "{}",
            serde_json::to_string_pretty(value)?
        )
        .map_err(map_stdout_err)?;
    } else {
        writeln!(std::io::stdout(), "{plain}").map_err(map_stdout_err)?;
    }
    Ok(())
}
fn artifact(path: &str, bytes: &[u8], force: bool, json_mode: bool, extra: Value) -> Result<()> {
    io::write(path, bytes, force)?;
    if json_mode {
        println!(
            "{}",
            json!({"output":path,"bytes":bytes.len(),"details":extra})
        );
    } else if extra.get("validation").and_then(Value::as_str) == Some("skipped") {
        println!("Wrote {} bytes to {path} (validation skipped)", bytes.len());
    } else {
        println!("Wrote {} bytes to {path}", bytes.len());
    }
    Ok(())
}
fn text_definition(id: &str) -> Result<text::TextDefinition> {
    if Path::new(id).is_file() {
        Ok(text::TextDefinition::from_json(&io::read(
            id,
            extract::MAX_DEFINITION_BYTES,
        )?)?)
    } else {
        Ok(text::builtin_definition(id)?)
    }
}
// Help accepts an exact supported command path, so a malformed action or an
// option missing its value cannot be mistaken for a successful help request.
fn command_help(words: &[String]) -> Result<bool> {
    let option_end = words.iter().position(|w| w == "--").unwrap_or(words.len());
    if !words[..option_end]
        .iter()
        .any(|w| matches!(w.as_str(), "--help" | "-h"))
    {
        return Ok(false);
    }
    let path: Vec<_> = words[..words.len() - 1]
        .iter()
        .map(String::as_str)
        .collect();
    if !words
        .last()
        .is_some_and(|w| matches!(w.as_str(), "--help" | "-h"))
    {
        return Err("help requires an exact command path followed by --help or -h".into());
    }
    let lines = match path.as_slice() {
        [] => HELP.to_owned(),
        ["assets", "discover"] => return discover::run(words.to_vec()).map(|()| true),
        ["assets", "search" | "search-corpus"] => {
            return assets::search_command(words.to_vec()).map(|()| true)
        }
        ["assets"] | ["assets", "export" | "extract" | "replace" | "verify" | "resolve-table"] => {
            assets::HELP.to_owned()
        }
        ["assets", "replace-batch"] => assets::REPLACE_BATCH_HELP.to_owned(),
        ["assets", "strings"] => assets::STRINGS_HELP.to_owned(),
        ["assets", "tile-usage"] => assets::TILE_USAGE_HELP.to_owned(),
        ["map"] | ["map", "verify" | "extract" | "markdown"] => map::HELP.to_owned(),
        ["ppu"] | ["ppu", "split"] => ppu::HELP.to_owned(),
        ["link"] => link::HELP.to_owned(),
        ["sound"]
        | ["sound", "list" | "render" | "render-all" | "sdk-discover" | "sdk-render" | "cell-render"] => {
            sound::HELP.to_owned()
        }
        ["wg-adapter"] => wg::ADAPTER_HELP.to_owned(),
        ["wg-decode"] => wg::DECODE_HELP.to_owned(),
        ["info" | "checksum" | "detect" | "capabilities" | "tiles" | "extract" | "patch"
        | "wg-server" | "interop"]
        | ["extract", "text" | "font" | "sound" | "codec"]
        | ["patch", "apply" | "create"] => {
            let prefix = path.join(" ");
            HELP.lines()
                .filter(|line| {
                    line.trim_start().starts_with(&format!("{prefix} "))
                        || (prefix == "interop" && line.starts_with("Experimental:"))
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        #[cfg(feature = "saves")]
        ["save"] | ["save", "decode" | "set" | "fix"] => {
            let prefix = path.join(" ");
            HELP.lines()
                .filter(|line| line.trim_start().starts_with(&format!("{prefix} ")))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return Err("unknown or malformed help command; see swankit --help".into()),
    };
    println!("{lines}\nSee docs/cli.md and the linked format guides for definitions and limits.");
    Ok(true)
}
fn run(words: Vec<String>) -> Result<()> {
    if command_help(&words)? {
        return Ok(());
    }
    if words == ["--version"] || words == ["-V"] {
        println!("swankit {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(
        words
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["--version", "--json"] | ["--json", "--version"] | ["-V", "--json"] | ["--json", "-V"]
    ) {
        println!(
            "{}",
            serde_json::to_string_pretty(&contract::build_identity())?
        );
        return Ok(());
    }
    if words.first().is_some_and(|s| s == "wg-adapter") {
        return wg::adapter(words.into_iter().skip(1).collect());
    }
    if words.first().is_some_and(|s| s == "map") {
        return map::run(words);
    }
    if words.first().is_some_and(|s| s == "ppu") {
        return ppu::run(words);
    }
    if words.first().is_some_and(|s| s == "assets") {
        if words
            .get(1)
            .is_some_and(|s| s == "search" || s == "search-corpus")
        {
            return assets::search_command(words);
        }
        if words.get(1).is_some_and(|s| s == "discover") {
            return discover::run(words);
        }
        return assets::run(words);
    }
    if words.first().is_some_and(|s| s == "wg-decode") {
        return wg::decode(words.into_iter().skip(1).collect());
    }
    if words.first().is_some_and(|s| s == "link")
        && words.len() == 2
        && matches!(words[1].as_str(), "--help" | "-h")
    {
        println!("{}", link::HELP);
        return Ok(());
    }
    if words.is_empty() || words == ["--help"] || words == ["help"] || words == ["-h"] {
        println!("{HELP}");
        return Ok(());
    }
    let mut a = Args::parse(words)?;
    let json_mode = a.flag("--json");
    let command = a
        .positional
        .first()
        .map(String::as_str)
        .unwrap_or("")
        .to_owned();
    match command.as_str() {
        "link" => {
            if json_mode {
                return Err("link does not accept --json".into());
            }
            link::run(&mut a)
        }
        "wg-server" => {
            if json_mode {
                return Err("wg-server does not accept --json".into());
            }
            wg_server::run(&mut a)
        }
        "interop" => {
            let server = a.flag("--server");
            a.finish(1)?;
            if !json_mode {
                return Err("interop requires --json".into());
            }
            swankit_ffi::protocol::serve(
                std::io::stdin().lock(),
                std::io::stdout().lock(),
                !server,
            )?;
            Ok(())
        }
        "capabilities" => {
            a.finish(1)?;
            let manifest = contract::capabilities_manifest();
            let plain = contract::format_capabilities_table(&manifest);
            emit(
                &serde_json::to_value(&manifest)?,
                &plain,
                json_mode,
                None,
                false,
            )
        }
        "info" => {
            a.finish(2)?;
            let info = Toolkit::new()?.info(&io::read(&a.positional[1], MAX_FILE)?)?;
            let plain = format!("{}: {} bytes, {}\nPublisher: {} ({:02x})\nGame ID: {:02x}, version: {}\nMapper: {}, save: {}\nChecksum: {:04x}, computed {:04x}, valid: {}\nOrientation: {}, bus: {} bit, ROM access: {} cycles\nDeclared ROM bytes: {:?}, matches file: {}\nReset: {:04x}:{:04x}",
                info.format, info.size_bytes, if info.color { "color" } else { "monochrome" }, info.publisher.unwrap_or("unknown"), info.publisher_id,
                info.game_id, info.version, info.mapper, info.save, info.checksum_footer, info.checksum_computed, info.checksum_ok,
                info.orientation, info.bus_width, info.rom_speed_cycles, info.declared_rom_bytes, info.declared_size_matches, info.reset_segment, info.reset_offset);
            emit(&serde_json::to_value(info)?, &plain, json_mode, None, false)
        }
        "checksum" => {
            let fix = a.flag("--fix");
            let output = a.value("--output");
            let force = a.flag("--force");
            a.finish(2)?;
            if output.is_some() && !fix {
                return Err("--output requires --fix".into());
            }
            let input_path = &a.positional[1];
            let mut bytes = io::read(input_path, MAX_FILE)?;
            let info = Toolkit::new()?.info(&bytes)?;
            if !fix {
                let value = json!({
                    "rom": input_path,
                    "bytes": bytes.len(),
                    "checksum_footer": info.checksum_footer,
                    "checksum_footer_hex": format!("{:04x}", info.checksum_footer),
                    "checksum_computed": info.checksum_computed,
                    "checksum_computed_hex": format!("{:04x}", info.checksum_computed),
                    "valid": info.checksum_ok,
                    "fixed": false,
                });
                let plain = format!(
                    "Checksum: {:04x}, computed: {:04x}, valid: {}",
                    info.checksum_footer, info.checksum_computed, info.checksum_ok
                );
                emit(&value, &plain, json_mode, None, false)
            } else {
                let fixed_sum = ws_assets::fix_checksum(&mut bytes)?;
                let target = output.as_deref().unwrap_or(input_path);
                io::write(target, &bytes, force)?;
                let value = json!({
                    "rom": input_path,
                    "output": target,
                    "bytes": bytes.len(),
                    "checksum_before": info.checksum_footer,
                    "checksum_before_hex": format!("{:04x}", info.checksum_footer),
                    "checksum_after": fixed_sum,
                    "checksum_after_hex": format!("{:04x}", fixed_sum),
                    "was_valid": info.checksum_ok,
                    "valid": true,
                    "fixed": true,
                });
                let plain = format!(
                    "Checksum: {:04x} -> {:04x} (wrote {} bytes to {target})",
                    info.checksum_footer,
                    fixed_sum,
                    bytes.len()
                );
                emit(&value, &plain, json_mode, None, false)
            }
        }
        "detect" => {
            if a.positional.len() < 2 {
                return Err("detect requires at least one file".into());
            }
            #[cfg(feature = "saves")]
            let save_name = a.value("--name");
            #[cfg(feature = "saves")]
            let context = if let Some(path) = a.value("--context") {
                swankit::save::context_from_json(&io::read(&path, extract::MAX_DEFINITION_BYTES)?)?
            } else {
                swankit::saves::DecodeContext::default()
            };
            #[cfg(feature = "saves")]
            if save_name.is_some() && a.positional.len() != 2 {
                return Err("detect --name requires exactly one input".into());
            }
            a.finish(a.positional.len())?;
            let toolkit = Toolkit::new()?;
            let mut results = Vec::new();
            let mut lines = Vec::new();
            for file in &a.positional[1..] {
                let bytes = io::read(file, MAX_FILE)?;
                let extension = Path::new(file).extension().and_then(|s| s.to_str());
                #[cfg(feature = "saves")]
                let found = toolkit.detect_with_save_context(
                    &bytes,
                    extension,
                    save_name.as_deref().unwrap_or(file),
                    &context,
                )?;
                #[cfg(not(feature = "saves"))]
                let found = toolkit.detect(&bytes, extension);
                lines.push(format!(
                    "{file}: {}{}",
                    found
                        .selected
                        .as_deref()
                        .unwrap_or(if found.candidates.is_empty() {
                            "unknown"
                        } else {
                            "ambiguous"
                        }),
                    if found.confidence.as_deref() == Some("structural") {
                        " (structural size candidate)"
                    } else {
                        ""
                    }
                ));
                #[cfg(feature = "saves")]
                if !found.save_definitions.is_empty() {
                    lines.push(format!(
                        "  Save definitions{}: {}",
                        if found.save_definitions.len() > 1 {
                            " (ambiguous)"
                        } else {
                            ""
                        },
                        found
                            .save_definitions
                            .iter()
                            .map(|c| c.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                results.push(json!({"file":file,"bytes":bytes.len(),"detection":found}));
            }
            emit(&json!(results), &lines.join("\n"), json_mode, None, false)
        }
        "tiles" => {
            let output = a.require("--output")?;
            let force = a.flag("--force");
            let snapshot = a.flag("--snapshot");
            let image = if snapshot {
                let color = a.flag("--color");
                let profile = match a.value("--profile").as_deref().unwrap_or("hardware") {
                    "hardware" => gfx::RenderProfile::Hardware,
                    "java" => gfx::RenderProfile::JavaDiagnostic,
                    _ => return Err("invalid render profile".into()),
                };
                let line_ports = a.value("--line-ports");
                a.finish(2)?;
                let bytes = io::read(&a.positional[1], 65536 + 256)?;
                if let Some(path) = line_ports {
                    let ports = io::read(&path, 144 * 256)?;
                    if ports.len() != 144 * 256 {
                        return Err("line ports must contain 144 rows of 256 bytes".into());
                    }
                    let rows: Vec<[u8; 256]> = ports
                        .chunks_exact(256)
                        .map(|row| row.try_into().unwrap())
                        .collect();
                    Toolkit::new()?.snapshot_with_line_ports(&bytes, color, profile, &rows)?
                } else {
                    Toolkit::new()?.snapshot(&bytes, color, profile)?
                }
            } else {
                let format = match a.require("--format")?.as_str() {
                    "2bpp" => gfx::TileFormat::Bpp2,
                    "4bpp-planar" => gfx::TileFormat::Bpp4Planar,
                    "4bpp-packed" => gfx::TileFormat::Bpp4Packed,
                    _ => return Err("invalid tile format".into()),
                };
                let offset = a.number("--offset", 0)?;
                let length = a.require("--length").and_then(|s| args::number(&s))?;
                let columns = u32::try_from(a.number("--columns", 16)?)?;
                let scale = u32::try_from(a.number("--scale", 1)?)?;
                a.finish(2)?;
                let bytes = io::read(&a.positional[1], MAX_FILE)?;
                Toolkit::new()?.tiles(
                    formatkit_core::bytes_at(&bytes, offset, length)?,
                    format,
                    &extract::grayscale(format.colors())?,
                    gfx::AtlasLayout {
                        arrangement: gfx::Arrangement::PLAIN,
                        columns,
                        scale,
                        max_bytes: extract::MAX_IMAGE_BYTES,
                    },
                )?
            };
            artifact(
                &output,
                &png::encode(&image)?,
                force,
                json_mode,
                json!({"width":image.width,"height":image.height}),
            )
        }
        "extract" => {
            let kind = a
                .positional
                .get(1)
                .cloned()
                .ok_or("extract requires text, font, sound or codec")?;
            let def = a.require("--def")?;
            let output = a.value("--output");
            let force = a.flag("--force");
            match kind.as_str() {
                "text" => {
                    let table = a.require("--table")?;
                    a.finish(3)?;
                    let value = Toolkit::new()?.extract_text(
                        &io::read(&a.positional[2], MAX_FILE)?,
                        &text_definition(&def)?,
                        &table,
                    )?;
                    let plain = value["strings"]
                        .as_array()
                        .ok_or("invalid text result")?
                        .iter()
                        .map(|s| {
                            format!(
                                "{:08x}\t{}",
                                s["offset"].as_u64().unwrap_or(0),
                                s["text"].as_str().unwrap_or("")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    emit(&value, &plain, json_mode, output.as_deref(), force)
                }
                "font" => {
                    let font = a.require("--font")?;
                    let columns = u32::try_from(a.number("--columns", 16)?)?;
                    a.finish(3)?;
                    let output = output.ok_or("font extraction requires --output")?;
                    let image = Toolkit::new()?.extract_font(
                        &io::read(&a.positional[2], MAX_FILE)?,
                        &text_definition(&def)?,
                        &font,
                        columns,
                    )?;
                    artifact(
                        &output,
                        &png::encode(&image)?,
                        force,
                        json_mode,
                        json!({"width":image.width,"height":image.height}),
                    )
                }
                "codec" => {
                    a.finish(3)?;
                    let output = output.ok_or("codec extraction requires --output")?;
                    let definition_bytes = io::read(&def, extract::MAX_DEFINITION_BYTES)?;
                    let selected = serde_json::from_slice::<Value>(&definition_bytes)
                        .ok()
                        .is_some_and(|v| {
                            v.get("codec").and_then(Value::as_str) == Some("lzss-be-units")
                        });
                    let definition: extract::CodecDefinition =
                        extract::definition(&definition_bytes).map_err(|e| {
                            if selected {
                                codec_refusal("invalid-definition", e)
                            } else {
                                Box::new(e)
                            }
                        })?;
                    let input = io::read(&a.positional[2], MAX_FILE).map_err(|e| {
                        if selected {
                            codec_refusal("input-io", e)
                        } else {
                            e
                        }
                    })?;
                    let (decoded, provenance) = Toolkit::new()?
                        .extract_codec_with_provenance(&input, &definition)
                        .map_err(|e| {
                            if selected {
                                codec_refusal(extract::token_refusal_reason(&e), e)
                            } else {
                                Box::new(e)
                            }
                        })?;
                    let details = if let Some(provenance) = provenance {
                        json!({"consumed":decoded.consumed,"provenance":provenance})
                    } else {
                        json!({"consumed":decoded.consumed})
                    };
                    artifact(&output, &decoded.bytes, force, json_mode, details).map_err(|e| {
                        if selected {
                            codec_refusal("output-io", e)
                        } else {
                            e
                        }
                    })
                }
                "sound" => {
                    a.finish(3)?;
                    let def: extract::SoundDefinition =
                        extract::definition(&io::read(&def, extract::MAX_DEFINITION_BYTES)?)?;
                    let value = Toolkit::new()?
                        .extract_sound(&io::read(&a.positional[2], MAX_FILE)?, &def)?;
                    let plain = serde_json::to_string_pretty(&value)?;
                    emit(&value, &plain, json_mode, output.as_deref(), force)
                }
                _ => Err("unknown extraction kind".into()),
            }
        }
        "patch" => {
            let action = a
                .positional
                .get(1)
                .cloned()
                .ok_or("patch requires apply or create")?;
            let output = a.require("--output")?;
            let force = a.flag("--force");
            let bytes = match action.as_str() {
                "apply" => {
                    let overlaps = match a.value("--overlap").as_deref().unwrap_or("reject") {
                        "reject" => patch::OverlapPolicy::Reject,
                        "last-write-wins" => patch::OverlapPolicy::LastWriteWins,
                        _ => return Err("invalid overlap policy".into()),
                    };
                    let growth = match a.value("--growth").as_deref().unwrap_or("reject") {
                        "reject" => patch::GrowthPolicy::Reject,
                        "zero-fill" => patch::GrowthPolicy::ZeroFill,
                        _ => return Err("invalid growth policy".into()),
                    };
                    a.finish(4)?;
                    let patches = io::read(&a.positional[2], MAX_FILE)?;
                    let base = io::read(&a.positional[3], MAX_FILE)?;
                    Toolkit::new()?.apply_patch(
                        &patches,
                        &base,
                        patch::ApplyOptions { overlaps, growth },
                    )?
                }
                "create" => {
                    let format_flag = a.value("--format");
                    a.finish(4)?;
                    let base = io::read(&a.positional[2], MAX_FILE)?;
                    let target = io::read(&a.positional[3], MAX_FILE)?;
                    let selected_format = match format_flag.as_deref() {
                        Some("ips") => patch::PatchFormat::Ips,
                        Some("bps") => patch::PatchFormat::Bps,
                        Some(other) => {
                            return Err(format!(
                                "unsupported patch format {other:?}; expected ips or bps"
                            )
                            .into())
                        }
                        None => {
                            if Path::new(&output)
                                .extension()
                                .and_then(|s| s.to_str())
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("bps"))
                            {
                                patch::PatchFormat::Bps
                            } else {
                                patch::PatchFormat::Ips
                            }
                        }
                    };
                    match selected_format {
                        patch::PatchFormat::Ips => Toolkit::new()?.create_patch(&base, &target)?,
                        patch::PatchFormat::Bps => {
                            Toolkit::new()?.create_bps_patch(&base, &target)?
                        }
                        patch::PatchFormat::Ups => unreachable!(),
                    }
                }
                _ => return Err("unknown patch action".into()),
            };
            artifact(&output, &bytes, force, json_mode, Value::Null)
        }
        "save" => {
            #[cfg(feature = "saves")]
            {
                save::run(a, json_mode)
            }
            #[cfg(not(feature = "saves"))]
            {
                Err("save commands require the saves feature".into())
            }
        }
        "sound" => sound::run(a, json_mode),
        _ => Err("unknown command; see swankit --help".into()),
    }
}
fn install_broken_pipe_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("");
        if msg.contains("failed printing to stdout") && msg.contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}
fn is_broken_pipe(err: &(dyn std::error::Error + 'static)) -> bool {
    err.downcast_ref::<StdoutBrokenPipe>().is_some()
}
fn main() {
    install_broken_pipe_hook();
    let words: Vec<_> = env::args_os().skip(1).collect();
    let json_mode = words.iter().any(|s| s == "--json");
    let parsed: Result<Vec<String>> = words
        .into_iter()
        .map(|s| {
            s.into_string()
                .map_err(|_| "arguments must be valid UTF-8".into())
        })
        .collect();
    if let Err(e) = parsed.and_then(run) {
        if is_broken_pipe(e.as_ref()) {
            std::process::exit(0);
        }
        if json_mode {
            if let Some(refusal) = e.downcast_ref::<CodecRefusal>() {
                eprintln!(
                    "{}",
                    json!({"schema":"swankit-codec-extraction/1","status":"refused","reason":refusal.reason,"error":refusal.message})
                );
            } else {
                eprintln!("{}", json!({"error":e.to_string()}));
            }
        } else {
            eprintln!("error: {e}");
        }
        std::process::exit(1);
    }
}
