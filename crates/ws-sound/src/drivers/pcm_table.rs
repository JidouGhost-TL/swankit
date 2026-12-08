//! Banked Ch2 PCM sample-table sound driver (12 kHz HBlank-streamed 8-bit PCM).
//!
//! Architecture:
//! - Audio is stored as raw unsigned 8-bit PCM (`0x80` = center/silence) across
//!   contiguous 64 KB ROM0 banks, streamed one byte per HBlank (`HTMR_FREQ = 1`,
//!   256 CPU cycles = 12,000 Hz) to `SND_CH2_VOL` (`port 0x89`) in Ch2 Voice
//!   mode (`SND_CTRL = 0x22`, `SND_VOICE_CTRL = 0x0F`).
//! - Table header in ROM0 bank `tbl_bank`:
//!   - `count: u16` (number of sample entries)
//!   - `base_off: u16` (equals `4 + count * 8`)
//!   - `count` x 8-byte records `(off_lo: u16, off_hi: u16, length: u16, _pad: u16)`.

use crate::drivers::common::{find_subslice, read_u16_le, PsgEventSink};
use crate::hardware::CPU_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack};
use formatkit_core::{Error, Result};

/// Sample-trigger signature (prefix before `<tbl_bank:u8>`):
/// `in al, 0xc2; push ax; push bx; push es; push di; mov al, <bank>`.
const TRIGGER_PREFIX: [u8; 7] = [0xe4, 0xc2, 0x50, 0x53, 0x06, 0x57, 0xb0];
/// Tail after `<tbl_bank:u8>`: `out 0xc2, al; les di, cs:[<far_ptr_off>]`.
const TRIGGER_MID: [u8; 5] = [0xe6, 0xc2, 0x2e, 0xc4, 0x3e];
/// Tail after `<far_ptr_off:u16>`: `mov ax, es:[di]; cmp cx, ax`.
const TRIGGER_TAIL: [u8; 5] = [0x26, 0x8b, 0x05, 0x3b, 0xc8];

/// CPU cycles per HBlank sample (`3,072,000 / 256 = 12,000 Hz`).
const CYCLES_PER_SAMPLE: u64 = 256;
/// Sample rate in Hz.
const SAMPLE_RATE_HZ: f32 = 12_000.0;
/// Maximum sample entries accepted from the table.
const MAX_SAMPLES: usize = 512;

/// One discovered raw 8-bit PCM entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmTableEntry {
    pub index: usize,
    pub file_offset: usize,
    pub length: usize,
    pub is_bgm: bool,
}

/// Complete discovery result for a banked Ch2 PCM sample-table ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmTableDiscovery {
    pub segment_file_offset: usize,
    pub table_bank: u8,
    pub entries: Vec<PcmTableEntry>,
}

impl PcmTableDiscovery {
    /// Convert discovered PCM entries into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.entries.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, e) in self.entries.iter().enumerate() {
            let est = (e.length as f32 / SAMPLE_RATE_HZ).clamp(0.5, 30.0);
            let (kind, name) = if e.is_bgm {
                bgm_num += 1;
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"))
            } else {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"))
            };
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: e.file_offset,
                first_track: e.index as u16,
                track_count: 1,
                channels: vec![1],
                estimated_seconds: est,
                kind,
            });
        }
        out
    }
}

/// True when the sample buffer is effectively silent (all bytes near `0x80` or `0x00`/`0xFF`).
fn is_silent_pcm(data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    let probe = &data[..data.len().min(2048)];
    let first = probe[0];
    probe.iter().all(|&b| b.abs_diff(first) <= 1)
}

/// Discover a banked Ch2 PCM sample-table driver in `rom`.
pub fn discover_pcm_table(rom: &[u8]) -> Option<PcmTableDiscovery> {
    let bank_count = rom.len() / 0x10000;
    if bank_count == 0 {
        return None;
    }

    let mut search = 0usize;
    while let Some(rel) = find_subslice(&rom[search..], &TRIGGER_PREFIX) {
        let pos = search + rel;
        search = pos + 1;

        if pos + 20 > rom.len() {
            break;
        }
        if rom[pos + 8..pos + 13] != TRIGGER_MID || rom[pos + 15..pos + 20] != TRIGGER_TAIL {
            continue;
        }

        let table_bank = rom[pos + 7];
        let Some(far_ptr_off) = read_u16_le(rom, pos + 13) else {
            continue;
        };
        let cs_base = pos & !0xffff;
        let ptr_file_off = cs_base.saturating_add(usize::from(far_ptr_off));
        let Some(tbl_off) = read_u16_le(rom, ptr_file_off) else {
            continue;
        };
        let Some(tbl_seg) = read_u16_le(rom, ptr_file_off + 2) else {
            continue;
        };
        if tbl_seg != 0x2000 {
            continue;
        }

        let tbl_file_off = (usize::from(table_bank) % bank_count)
            .saturating_mul(0x10000)
            .saturating_add(usize::from(tbl_off));
        if tbl_file_off + 4 > rom.len() {
            continue;
        }
        let Some(count_u16) = read_u16_le(rom, tbl_file_off) else {
            continue;
        };
        let count = usize::from(count_u16);
        let Some(base_off) = read_u16_le(rom, tbl_file_off + 2) else {
            continue;
        };
        if count == 0 || count > MAX_SAMPLES {
            continue;
        }
        // Strong structural invariant: `base_off == 4 + count * 8`.
        let expected_base = 4usize.saturating_add(count.saturating_mul(8));
        if usize::from(base_off) != expected_base {
            continue;
        }
        if tbl_file_off.saturating_add(expected_base) > rom.len() {
            continue;
        }

        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let rec = tbl_file_off + 4 + i * 8;
            let off_lo = read_u16_le(rom, rec)?;
            let off_hi = read_u16_le(rom, rec + 2)?;
            let length = usize::from(read_u16_le(rom, rec + 4)?);
            if length == 0 {
                continue;
            }
            let sum = u32::from(off_lo) + u32::from(base_off);
            let full_off = (sum & 0xffff) as usize;
            let carry = (sum >> 16) as u16;
            let entry_bank = off_hi
                .wrapping_add(u16::from(table_bank))
                .wrapping_add(carry) as u8;
            let file_offset = (usize::from(entry_bank) % bank_count)
                .saturating_mul(0x10000)
                .saturating_add(full_off);
            let Some(sample_slice) =
                rom.get(file_offset..file_offset.saturating_add(length).min(rom.len()))
            else {
                continue;
            };
            if is_silent_pcm(sample_slice) {
                continue;
            }
            entries.push(PcmTableEntry {
                index: i,
                file_offset,
                length: sample_slice.len(),
                is_bgm: sample_slice.len() >= 24_000,
            });
        }

        if entries.is_empty() {
            continue;
        }

        return Some(PcmTableDiscovery {
            segment_file_offset: tbl_file_off,
            table_bank,
            entries,
        });
    }

    None
}

/// Synthesize a discovered banked Ch2 PCM sample into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_pcm_table_track_wav(
    rom: &[u8],
    disc: &PcmTableDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let entry = disc.entries.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let end = entry
        .file_offset
        .saturating_add(entry.length)
        .min(rom.len());
    let sample = rom
        .get(entry.file_offset..end)
        .ok_or_else(|| Error::Malformed("pcm-table sample out of bounds".into()))?;

    let clamped_secs = clamp_render_seconds(max_seconds);
    let max_samples =
        ((f64::from(clamped_secs) * f64::from(CPU_HZ)) / CYCLES_PER_SAMPLE as f64).round() as usize;
    let count = sample.len().min(max_samples);

    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x22); // Ch2 enabled + Ch2 Voice mode
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x94, 0x0f); // Ch2 Voice full volume
    sink.write_port(0, 0x88, 0x00);
    sink.write_port(0, 0x8a, 0x00);
    sink.write_port(0, 0x8b, 0x00);

    let mut emitted = 0usize;
    for &byte in &sample[..count] {
        if sink.is_full() {
            break;
        }
        let cycle = (emitted as u64).saturating_mul(CYCLES_PER_SAMPLE);
        sink.write_port(cycle, 0x89, byte);
        emitted += 1;
    }

    let tail_cycle = (emitted as u64).saturating_mul(CYCLES_PER_SAMPLE);
    sink.write_port(tail_cycle, 0x89, 0x80);
    // Add 100 ms silence tail for clean release.
    let total_cycles = tail_cycle.saturating_add(1200 * CYCLES_PER_SAMPLE);
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_rom() -> Vec<u8> {
        // 128 KB ROM: bank 0 = PCM table + samples, bank 1 = driver code.
        let mut rom = vec![0x80u8; 0x20000];
        let code = 0x10000usize;

        // Place trigger signature at code+0x0100: tbl_bank=0x00, far_ptr at cs:0x0200 -> 2000:0000
        let p = code + 0x0100;
        rom[p..p + 7].copy_from_slice(&TRIGGER_PREFIX);
        rom[p + 7] = 0x00;
        rom[p + 8..p + 13].copy_from_slice(&TRIGGER_MID);
        rom[p + 13..p + 15].copy_from_slice(&0x0200u16.to_le_bytes());
        rom[p + 15..p + 20].copy_from_slice(&TRIGGER_TAIL);
        rom[code + 0x0200..code + 0x0202].copy_from_slice(&0x0000u16.to_le_bytes());
        rom[code + 0x0202..code + 0x0204].copy_from_slice(&0x2000u16.to_le_bytes());

        // Table at bank 0 offset 0: count=2, base_off=20 (4 + 2*8)
        rom[0..2].copy_from_slice(&2u16.to_le_bytes());
        rom[2..4].copy_from_slice(&20u16.to_le_bytes());
        // Entry 0: off_lo=0, off_hi=0, len=1200 (100ms audible square PCM)
        rom[4..6].copy_from_slice(&0u16.to_le_bytes());
        rom[6..8].copy_from_slice(&0u16.to_le_bytes());
        rom[8..10].copy_from_slice(&1200u16.to_le_bytes());
        // Entry 1: silent stub (all 0x80)
        rom[12..14].copy_from_slice(&1200u16.to_le_bytes());
        rom[14..16].copy_from_slice(&0u16.to_le_bytes());
        rom[16..18].copy_from_slice(&200u16.to_le_bytes());

        // Write audible 400 Hz square wave into entry 0 (offset 20..1220)
        for i in 0..1200usize {
            rom[20 + i] = if (i / 15) % 2 == 0 { 0xd0 } else { 0x30 };
        }
        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_pcm_table() {
        let rom = build_synthetic_rom();
        let disc = discover_pcm_table(&rom).expect("should discover pcm-table");
        // Silent entry 1 filtered out, only entry 0 remains.
        assert_eq!(disc.entries.len(), 1);
        assert_eq!(disc.entries[0].length, 1200);

        let wav = render_pcm_table_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
        assert!(wav.len() > 44);
        let (pairs, _) = wav[44..].as_chunks::<2>();
        let peak = pairs
            .iter()
            .map(|&b| i16::from_le_bytes(b).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
