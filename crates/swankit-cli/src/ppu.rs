//! `swankit ppu`: WonderSwan hardware PPU X-Ray layer inspection and splitting.
use crate::{args::Args, emit, io, png, Result, MAX_FILE};
use formatkit_core::Image;
use serde_json::json;
use std::path::Path;
use swankit::gfx::{self, MONO_RAM_SIZE, PORTS_SIZE};

pub const HELP: &str = "swankit ppu: WonderSwan hardware PPU X-Ray layer tools
  ppu split --ram RAM_BIN --ports PORTS_BIN -o OUT_DIR [--force] [--json]
Splits a WonderSwan Work RAM dump (>= 16 KiB Mono or 64 KiB WSC) and a 256-byte
I/O port dump into 224x144 RGBA PNGs: composite.png, bg1.png, bg2.png, and oam.png.
bg1.png, bg2.png, and oam.png preserve transparent alpha where no pixel is drawn,
honoring color-0 transparency, layer enable flags, and BG2/Sprite windows across
Mono 2bpp, Color 2bpp, Color 4bpp Planar, and Color 4bpp Packed modes.
-o accepts --output or --out-dir as aliases; --force overwrites existing PNGs.";

pub fn run(words: Vec<String>) -> Result<()> {
    let normalized: Vec<String> = words
        .into_iter()
        .map(|w| match w.as_str() {
            "-o" | "--out-dir" => "--output".to_owned(),
            _ => w,
        })
        .collect();
    let mut a = Args::parse(normalized)?;
    let json_mode = a.flag("--json");
    let action = a
        .positional
        .get(1)
        .cloned()
        .ok_or("ppu requires a subcommand (split); see swankit ppu --help")?;
    match action.as_str() {
        "split" => split(a, json_mode),
        _ => Err(format!("unknown ppu subcommand: {action}; see swankit ppu --help").into()),
    }
}

fn split(mut a: Args, json_mode: bool) -> Result<()> {
    let ram_path = a.require("--ram")?;
    let ports_path = a.require("--ports")?;
    let out_dir = a.require("--output")?;
    let force = a.flag("--force");
    a.finish(2)?;

    let ram = io::read(&ram_path, MAX_FILE)?;
    if ram.len() < MONO_RAM_SIZE {
        return Err(format!(
            "RAM dump must be at least {MONO_RAM_SIZE} bytes (0x{MONO_RAM_SIZE:x}), got {}",
            ram.len()
        )
        .into());
    }
    let ports = io::read(&ports_path, MAX_FILE)?;
    if ports.len() < PORTS_SIZE {
        return Err(format!(
            "ports dump must be at least {PORTS_SIZE} bytes, got {}",
            ports.len()
        )
        .into());
    }

    let layers = gfx::render_ppu_layers(&ram, &ports)?;
    let dir = Path::new(&out_dir);
    std::fs::create_dir_all(dir)?;

    let composite_path = dir.join("composite.png");
    let bg1_path = dir.join("bg1.png");
    let bg2_path = dir.join("bg2.png");
    let oam_path = dir.join("oam.png");

    write_layer_png(
        &composite_path,
        layers.width,
        layers.height,
        layers.composite,
        force,
    )?;
    write_layer_png(&bg1_path, layers.width, layers.height, layers.bg1, force)?;
    write_layer_png(&bg2_path, layers.width, layers.height, layers.bg2, force)?;
    write_layer_png(&oam_path, layers.width, layers.height, layers.oam, force)?;

    let composite_str = composite_path.to_string_lossy().into_owned();
    let bg1_str = bg1_path.to_string_lossy().into_owned();
    let bg2_str = bg2_path.to_string_lossy().into_owned();
    let oam_str = oam_path.to_string_lossy().into_owned();

    let value = json!({
        "width": layers.width,
        "height": layers.height,
        "mode": layers.mode.as_str(),
        "bg1_enabled": layers.bg1_enabled,
        "bg2_enabled": layers.bg2_enabled,
        "oam_enabled": layers.oam_enabled,
        "sprite_count": layers.sprite_count,
        "outputs": {
            "composite": composite_str,
            "bg1": bg1_str,
            "bg2": bg2_str,
            "oam": oam_str,
        }
    });
    let plain = format!(
        "PPU split: {}x{} ({})\nLayers: bg1={} bg2={} oam={} ({} sprites)\nOutputs:\n  composite: {}\n  bg1: {}\n  bg2: {}\n  oam: {}",
        layers.width,
        layers.height,
        layers.mode.as_str(),
        if layers.bg1_enabled { "on" } else { "off" },
        if layers.bg2_enabled { "on" } else { "off" },
        if layers.oam_enabled { "on" } else { "off" },
        layers.sprite_count,
        composite_str,
        bg1_str,
        bg2_str,
        oam_str,
    );
    emit(&value, &plain, json_mode, None, false)
}

fn write_layer_png(path: &Path, width: u32, height: u32, rgba: Vec<u8>, force: bool) -> Result<()> {
    let image = Image::try_new(width, height, rgba)?;
    let bytes = png::encode(&image)?;
    io::write(&path.to_string_lossy(), &bytes, force)
}
