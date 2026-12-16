//! Map verification against its ROM: decoding, ranges, overlaps, free space,
//! references, plus coverage statistics.
use crate::check_identity;
use crate::data::{decode_asset, validate_reservations_with_decoded};
use crate::extract::verify_asset_render;
use crate::map::{Asset, AssetMap, Kind};
use crate::refs::{reference_matches, references_for};
use crate::text::Charmaps;
use formatkit_core::Result;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub id: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifyReport {
    pub assets: usize,
    pub references: usize,
    pub errors: Vec<Finding>,
    /// Union of stored asset bytes.
    pub mapped_bytes: usize,
    pub free_bytes: usize,
    pub rom_bytes: usize,
    /// Stored bytes and counts by kind.
    pub by_kind: BTreeMap<String, (usize, usize)>,
    /// Stored bytes by confidence.
    pub by_confidence: BTreeMap<String, usize>,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
    pub fn coverage(&self) -> f64 {
        self.mapped_bytes as f64 / self.rom_bytes.max(1) as f64
    }
}

fn union(mut ranges: Vec<(usize, usize)>) -> usize {
    ranges.sort();
    let (mut total, mut end) = (0usize, 0usize);
    for (start, stop) in ranges {
        if stop > end {
            total += stop - start.max(end);
            end = stop;
        }
    }
    total
}

/// Check every declared fact. Errors are collected; the ROM identity must match.
pub fn verify(map: &AssetMap, charmaps: &Charmaps, rom: &[u8]) -> Result<VerifyReport> {
    verify_map(map, charmaps, rom, PaletteIndex::Hardware)
}

pub(crate) enum PaletteIndex {
    Hardware,
    Relative,
}

pub(crate) fn verify_map(
    map: &AssetMap,
    charmaps: &Charmaps,
    rom: &[u8],
    palette_index: PaletteIndex,
) -> Result<VerifyReport> {
    check_identity(map, rom)?;
    let mut report = VerifyReport {
        assets: map.assets.len(),
        rom_bytes: rom.len(),
        ..VerifyReport::default()
    };
    let mut err = |id: &str, message: String| {
        report.errors.push(Finding {
            id: id.into(),
            message,
        })
    };
    let asset_index: HashMap<&str, (&Asset, usize)> = map
        .assets
        .iter()
        .enumerate()
        .map(|(idx, a)| (a.id.as_str(), (a, idx)))
        .collect();
    let decoded_all: Vec<_> = map
        .assets
        .iter()
        .map(|asset| decode_asset(map, charmaps, rom, &asset.id))
        .collect();

    let mut ranges: Vec<(usize, usize, &str)> = Vec::with_capacity(map.assets.len());
    if let Err(e) = validate_reservations_with_decoded(map, &decoded_all, rom.len()) {
        err("reserved_capacity", e.to_string());
    }
    for (asset, decoded_res) in map.assets.iter().zip(&decoded_all) {
        let stored = match decoded_res {
            Ok(s) => {
                ranges.push((s.offset, s.offset + s.length, asset.id.as_str()));
                let e = report.by_kind.entry(asset.kind.name().into()).or_default();
                e.0 += s.length;
                e.1 += 1;
                *report
                    .by_confidence
                    .entry(format!("{:?}", asset.confidence).to_lowercase())
                    .or_default() += s.length;
                s
            }
            Err(e) => {
                err(&asset.id, format!("does not decode: {e}"));
                continue;
            }
        };
        if let Err(e) = verify_asset_render(map, charmaps, rom, asset, stored) {
            err(
                &asset.id,
                format!("{} does not render or parse: {e}", asset.kind.name()),
            );
        }
        // Palette byte-level integrity checks (P0-C, P0-D).
        if asset.kind == Kind::Palette {
            match asset.format.palette_format.as_deref().unwrap_or("rgb444") {
                "rgb444" | "rgb444-4color" => {
                    let (chunks, _) = stored.decoded.as_chunks::<2>();
                    let total_words = chunks.len();
                    let bad_words = chunks
                        .iter()
                        .filter(|&&c| (u16::from_le_bytes(c) & 0xF000) != 0)
                        .count();
                    if let Some(expected) = &asset.format.rgb444_high_nibbles {
                        if chunks
                            .iter()
                            .map(|word| word[1] >> 4)
                            .ne(expected.iter().copied())
                        {
                            err(
                                &asset.id,
                                "rgb444 high nibbles differ from the recorded sequence".into(),
                            );
                        }
                    } else if total_words > 0 && bad_words * 100 > total_words * 5 {
                        err(
                            &asset.id,
                            format!(
                                "corrupted rgb444 palette: {bad_words}/{total_words} words ({:.1}%) have non-zero high nibble",
                                bad_words as f64 * 100.0 / total_words as f64
                            ),
                        );
                    }
                }
                "mono-lut" => {
                    if let Some((idx, &b)) = stored
                        .decoded
                        .iter()
                        .enumerate()
                        .find(|(_, &b)| (b & 0x88) != 0)
                    {
                        err(
                            &asset.id,
                            format!(
                                "invalid mono-lut palette: byte {idx} ({b:#04x}) has nibble > 7"
                            ),
                        );
                    }
                }
                _ => {}
            }
        }
        // Palette relation checks (P0-A, P0-B, P0-E).
        if let Some(pal_id) = asset.relations.palette.as_deref() {
            match asset_index.get(pal_id) {
                // Legacy maps can define named palettes at map scope. The
                // renderer groups their colors into banks of sixteen.
                None if map.palettes.contains_key(pal_id)
                    && !asset.inline_palettes.contains_key(pal_id) =>
                {
                    let banks = map.palettes[pal_id].colors.len().div_ceil(16);
                    let index = asset.format.palette_index.unwrap_or_default().usize()?;
                    if index >= banks {
                        err(
                            &asset.id,
                            format!("palette index {index} outside {pal_id:?} ({banks} banks)"),
                        );
                    }
                }
                None => err(
                    &asset.id,
                    format!(
                        "dangling relations.palette {pal_id:?}: target id does not exist in entries"
                    ),
                ),
                Some((target, _)) if target.kind != Kind::Palette => err(
                    &asset.id,
                    format!(
                        "relations.palette {pal_id:?} targets {} entry, expected palette",
                        target.kind.name()
                    ),
                ),
                Some((target, target_idx)) => {
                    let pal_fmt = target.format.palette_format.as_deref().unwrap_or("rgb444");
                    if asset.kind == Kind::Tiles
                        && asset.format.bpp == Some(4)
                        && matches!(pal_fmt, "mono-lut" | "rgb444-4color")
                    {
                        err(
                            &asset.id,
                            format!(
                                "4bpp tileset cannot reference {pal_fmt} palette {:?}",
                                target.id
                            ),
                        );
                    }
                    if let Ok(target_stored) = &decoded_all[*target_idx] {
                        let stride = match pal_fmt {
                            "rgb444" => Some(32usize),
                            "rgb444-4color" => Some(8usize),
                            "mono-lut" => Some(2usize),
                            _ => None,
                        };
                        if let Some(stride) = stride {
                            let n_sub = target_stored.decoded.len() / stride;
                            // Native previews use the bank assigned by gfx::palette_colors.
                            // Formatkit v1 also requires the index to fit the entry itself.
                            let first = match palette_index {
                                PaletteIndex::Hardware => {
                                    target.format.palette_index.unwrap_or_default().usize()?
                                }
                                PaletteIndex::Relative => 0,
                            };
                            if let Some(pal_idx_num) = asset.format.palette_index {
                                match pal_idx_num.usize() {
                                    Ok(pal_idx) if pal_idx < first || pal_idx - first >= n_sub => err(
                                        &asset.id,
                                        format!(
                                            "palette_index {pal_idx} out of bounds for palette {:?} ({n_sub} sub-palette(s) starting at {first})",
                                            target.id
                                        ),
                                    ),
                                    Err(_) => err(
                                        &asset.id,
                                        format!(
                                            "palette_index exceeds address width for palette {:?}",
                                            target.id
                                        ),
                                    ),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
        match references_for(map, &asset.id) {
            Ok(refs) => {
                for r in refs {
                    report.references += 1;
                    let target = asset.offset.0 as usize;
                    match reference_matches(rom, r.at, &r.encoding, target) {
                        Ok((false, stored, expected)) => err(
                            &asset.id,
                            format!(
                                "reference at {:#x} ({}) holds {stored:#x}, expected {expected:#x}",
                                r.at, r.source
                            ),
                        ),
                        Ok(_) => {}
                        Err(e) => err(&asset.id, format!("reference at {:#x}: {e}", r.at)),
                    }
                }
            }
            Err(e) => err(&asset.id, e.to_string()),
        }
        if asset.kind == Kind::PointerTable && asset.format.pointer.is_none() {
            err(&asset.id, "pointer table needs format.pointer".into());
        }
    }
    let mut sorted = ranges.clone();
    sorted.sort();
    for (i, a) in sorted.iter().enumerate() {
        for b in sorted[i + 1..].iter().take_while(|b| b.0 < a.1) {
            let declared = |x: &str, y: &str| {
                asset_index
                    .get(x)
                    .map(|(asset, _)| asset.overlaps.iter().any(|o| o == y))
                    .unwrap_or(false)
            };
            if !declared(a.2, b.2) && !declared(b.2, a.2) {
                err(
                    a.2,
                    format!(
                        "overlaps {} ({:#x}..{:#x} vs {:#x}..{:#x}) without a declaration",
                        b.2, a.0, a.1, b.0, b.1
                    ),
                );
            }
        }
    }
    let mut free = Vec::new();
    for f in &map.free_space {
        let (Ok(start), Ok(len)) = (f.offset.usize(), f.length.usize()) else {
            err("free_space", "range exceeds address width".into());
            continue;
        };
        let end = start.saturating_add(len);
        if len == 0 || end > rom.len().saturating_sub(ws_rom::FOOTER_SIZE) {
            err(
                "free_space",
                format!("{start:#x}+{len:#x} is empty, outside the ROM or in the footer"),
            );
            continue;
        }
        if let Some(a) = sorted
            .iter()
            .take_while(|a| a.0 < end)
            .find(|a| start < a.1)
        {
            err(
                "free_space",
                format!("{start:#x}..{end:#x} overlaps asset {}", a.2),
            );
        }
        if let Some(fill) = f.fill {
            if let Some(p) = rom[start..end].iter().position(|&b| u64::from(b) != fill.0) {
                err(
                    "free_space",
                    format!("{:#x} is not the declared fill {:#x}", start + p, fill.0),
                );
            }
        } else if !f
            .note
            .as_deref()
            .is_some_and(|n| n.starts_with("released by relocating "))
        {
            let expected = rom[start];
            if let Some(p) = rom[start..end].iter().position(|&b| b != expected) {
                err(
                    "free_space",
                    format!(
                        "{start:#x}..{end:#x} is not uniform fill (byte at {:#x} is {:#04x}, expected {expected:#04x})",
                        start + p,
                        rom[start + p]
                    ),
                );
            }
        }
        free.push((start, end));
    }
    report.free_bytes = union(free);
    report.mapped_bytes = union(ranges.iter().map(|r| (r.0, r.1)).collect());
    Ok(report)
}
