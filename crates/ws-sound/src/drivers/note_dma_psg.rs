#![forbid(unsafe_code)]
//! HBlank 2-byte-pair PSG + Sound DMA PCM driver discovery and bounded WAV synthesis.
//!
//! Recognizes a dual-mode sound engine combining:
//! 1. An HBlank-timer PSG sequencer reading `(note, duration)` byte pairs from
//!    banked ROM (`0x1F` = rest, `0xFF` = end/loop) with a linear-segment pitch
//!    table and 4-waveform table.
//! 2. A Sound DMA 8-bit unsigned PCM player feeding Channel 2 Voice DAC (`0x89`).

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, seg_off_to_rom, PsgEventSink,
};
use crate::hardware::CPU_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack};
use formatkit_core::{Error, Result};
use std::collections::HashSet;

/// Maximum number of discovered tracks per ROM.
const MAX_TRACKS: usize = 256;

/// Unique HBlank PSG ISR note-fetch signature:
/// `mov bx, [0x0c46]; mov al, [bx+0x84]; mov ah, 0; add ax, ax; mov dx, imm16`
const DRIVER_SIG: [u8; 13] = [
    0x8b, 0x1e, 0x46, 0x0c, 0x8a, 0x87, 0x84, 0x00, 0xb4, 0x00, 0x03, 0xc0, 0xba,
];

/// WonderSwan scanline length in CPU cycles.
const CYCLES_PER_SCANLINE: u64 = 256;
/// WonderSwan Sound DMA rate 0 (`4000 Hz` -> `3_072_000 / 4000 = 768` cycles/sample).
const SDMA_CYCLES_PER_SAMPLE: u64 = 768;

#[derive(Debug, Clone)]
pub enum NoteDmaTrackKind {
    Psg {
        htmr_freq: u16,
        looping: bool,
        byte_len: usize,
    },
    DmaPcm {
        byte_len: usize,
    },
}

#[derive(Debug, Clone)]
pub struct NoteDmaTrack {
    pub index: usize,
    pub file_offset: usize,
    pub kind: NoteDmaTrackKind,
}

#[derive(Debug, Clone)]
pub struct NoteDmaDiscovery {
    pub pitch_segment: u16,
    pub wave_segment: u16,
    pub pitch_file_offset: usize,
    pub wave_file_offset: usize,
    pub tracks: Vec<NoteDmaTrack>,
}

impl NoteDmaDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.tracks
            .iter()
            .enumerate()
            .map(|(i, t)| match t.kind {
                NoteDmaTrackKind::Psg { .. } => {
                    bgm_num += 1;
                    DiscoveredTrack {
                        index: i,
                        name: format!("BGM {:02}", bgm_num),
                        offset: t.file_offset,
                        first_track: t.index as u16,
                        track_count: 1,
                        channels: vec![0],
                        estimated_seconds: 30.0,
                        kind: "bgm".to_owned(),
                    }
                }
                NoteDmaTrackKind::DmaPcm { byte_len } => {
                    sfx_num += 1;
                    let est = (byte_len as f32 / 4000.0).clamp(0.5, 30.0);
                    DiscoveredTrack {
                        index: i,
                        name: format!("SFX {:02}", sfx_num),
                        offset: t.file_offset,
                        first_track: t.index as u16,
                        track_count: 1,
                        channels: vec![1],
                        estimated_seconds: est,
                        kind: "sfx".to_owned(),
                    }
                }
            })
            .collect()
    }
}

fn resolve_banked_or_linear(rom_len: usize, call_pos: usize, seg: u16, off: u16) -> Option<usize> {
    if (0x2000..0x3000).contains(&seg) {
        let bank_base = call_pos & !0xffff;
        let rel = (usize::from(seg - 0x2000) << 4).saturating_add(usize::from(off));
        let fo = bank_base.saturating_add(rel);
        (fo < rom_len).then_some(fo)
    } else {
        seg_off_to_rom(rom_len, seg, off)
    }
}

fn measure_psg_stream(rom: &[u8], start: usize) -> Option<usize> {
    let mut has_note = false;
    let mut pos = 0usize;
    while pos + 1 < 0x1000 {
        let note = *rom.get(start + pos)?;
        let dur = *rom.get(start + pos + 1)?;
        if note == 0xff || dur == 0xff {
            return has_note.then_some(pos);
        }
        if note != 0x1f && dur > 0 {
            has_note = true;
        }
        pos += 2;
    }
    has_note.then_some(pos)
}

/// Discover an HBlank 2-byte-pair PSG + Sound DMA PCM driver in `rom`.
pub fn discover_note_dma_psg(rom: &[u8]) -> Result<NoteDmaDiscovery> {
    if rom.len() < 0x20000 {
        return Err(Error::Malformed(
            "ROM too small for note-DMA PSG driver".into(),
        ));
    }

    let mut search_from = 0usize;
    while let Some(rel) = find_subslice(&rom[search_from..], &DRIVER_SIG) {
        let sig_pos = search_from + rel;
        search_from = sig_pos + 1;

        let Some(pitch_segment) = read_u16_le(rom, sig_pos + 13) else {
            continue;
        };
        let Some(pitch_file_offset) = linear_seg_to_file_offset(rom.len(), pitch_segment) else {
            continue;
        };

        // Extract wave segment from `mov word ptr [bp-4], wave_seg` (`c7 46 fc ?? ??`) after sig.
        let mut wave_segment = pitch_segment.wrapping_add(0x000d);
        let post_end = (sig_pos + 0x180).min(rom.len());
        if let Some(wrel) = find_subslice(&rom[sig_pos..post_end], &[0xc7, 0x46, 0xfc]) {
            if let Some(wseg) = read_u16_le(rom, sig_pos + wrel + 3) {
                wave_segment = wseg;
            }
        }
        let Some(wave_file_offset) = linear_seg_to_file_offset(rom.len(), wave_segment) else {
            continue;
        };

        // Extract far-call segment from ISR install (`c7 47 06 [seg_lo seg_hi]`) before sig.
        let pre_start = sig_pos.saturating_sub(0x120);
        let Some(irel) = find_subslice(&rom[pre_start..sig_pos], &[0xc7, 0x47, 0x06]) else {
            continue;
        };
        let Some(call_seg) = read_u16_le(rom, pre_start + irel + 3) else {
            continue;
        };
        let Some(call_seg_fo) = linear_seg_to_file_offset(rom.len(), call_seg) else {
            continue;
        };

        // PSG start is at `sig_pos + 0x96`, SDMA start is at `sig_pos - 0x227`.
        let psg_start_fo = sig_pos.saturating_add(0x96);
        let sdma_start_fo = sig_pos.saturating_sub(0x227);
        let psg_off = psg_start_fo
            .checked_sub(call_seg_fo)
            .and_then(|d| u16::try_from(d).ok());
        let sdma_off = sdma_start_fo
            .checked_sub(call_seg_fo)
            .and_then(|d| u16::try_from(d).ok());

        let mut tracks = Vec::new();
        let mut seen_offsets = HashSet::new();

        // 1. Scan far calls to the PSG start entry point.
        if let Some(poff) = psg_off {
            let call_pat = [
                0x9a,
                poff as u8,
                (poff >> 8) as u8,
                call_seg as u8,
                (call_seg >> 8) as u8,
            ];
            let mut p = 0usize;
            while let Some(r) = find_subslice(&rom[p..], &call_pat) {
                if tracks.len() >= MAX_TRACKS {
                    break;
                }
                let pos = p + r;
                p = pos + 1;
                if pos < 23 {
                    continue;
                }
                // Expected stack setup:
                // -23: 68 [freq16]
                // -20: 6a [loop8]
                // -18: 68 [seg16] 68 [off16] (x3)
                if rom[pos - 23] != 0x68
                    || rom[pos - 20] != 0x6a
                    || rom[pos - 6] != 0x68
                    || rom[pos - 3] != 0x68
                {
                    continue;
                }
                let htmr_freq = read_u16_le(rom, pos - 22).unwrap_or(0xc0).max(1);
                let looping = rom[pos - 19] != 0;
                let seg = read_u16_le(rom, pos - 5).unwrap_or(0);
                let off = read_u16_le(rom, pos - 2).unwrap_or(0);
                let Some(fo) = resolve_banked_or_linear(rom.len(), pos, seg, off) else {
                    continue;
                };
                if seen_offsets.contains(&fo) {
                    continue;
                }
                if let Some(byte_len) = measure_psg_stream(rom, fo) {
                    seen_offsets.insert(fo);
                    let idx = tracks.len();
                    tracks.push(NoteDmaTrack {
                        index: idx,
                        file_offset: fo,
                        kind: NoteDmaTrackKind::Psg {
                            htmr_freq,
                            looping,
                            byte_len,
                        },
                    });
                }
            }
        }

        // 2. Scan far calls to the SDMA PCM entry point.
        if let Some(soff) = sdma_off {
            let call_pat = [
                0x9a,
                soff as u8,
                (soff >> 8) as u8,
                call_seg as u8,
                (call_seg >> 8) as u8,
            ];
            let mut p = 0usize;
            while let Some(r) = find_subslice(&rom[p..], &call_pat) {
                if tracks.len() >= MAX_TRACKS {
                    break;
                }
                let pos = p + r;
                p = pos + 1;
                if pos < 15 {
                    continue;
                }
                // Expected stack setup:
                // -15: 68 [seg16]  -12: 68 [off16]  -9: 6a 00  -7: 6a 00  -5: 68 [len16]  -2: 6a [prio]
                if rom[pos - 15] != 0x68
                    || rom[pos - 12] != 0x68
                    || rom[pos - 5] != 0x68
                    || rom[pos - 2] != 0x6a
                {
                    continue;
                }
                let seg = read_u16_le(rom, pos - 14).unwrap_or(0);
                let off = read_u16_le(rom, pos - 11).unwrap_or(0);
                let len = usize::from(read_u16_le(rom, pos - 4).unwrap_or(0));
                if len < 64 {
                    continue;
                }
                let Some(fo) = resolve_banked_or_linear(rom.len(), pos, seg, off) else {
                    continue;
                };
                if fo.saturating_add(len) > rom.len() || seen_offsets.contains(&fo) {
                    continue;
                }
                seen_offsets.insert(fo);
                let idx = tracks.len();
                tracks.push(NoteDmaTrack {
                    index: idx,
                    file_offset: fo,
                    kind: NoteDmaTrackKind::DmaPcm { byte_len: len },
                });
            }
        }

        if !tracks.is_empty() {
            return Ok(NoteDmaDiscovery {
                pitch_segment,
                wave_segment,
                pitch_file_offset,
                wave_file_offset,
                tracks,
            });
        }
    }

    Err(Error::Malformed("note-DMA PSG driver not found".into()))
}

/// Synthesize one discovered note-DMA PSG or SDMA PCM track to a bounded WAV.
pub fn render_note_dma_track_wav(
    rom: &[u8],
    disc: &NoteDmaDiscovery,
    track_index: usize,
    seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc
        .tracks
        .get(track_index)
        .ok_or_else(|| Error::Malformed("note-DMA track index out of range".into()))?;
    let clamped_sec = clamp_render_seconds(seconds);
    let max_cycles = (f64::from(clamped_sec) * f64::from(CPU_HZ)).round() as u64;

    let mut sink = PsgEventSink::new();

    match track.kind {
        NoteDmaTrackKind::Psg {
            htmr_freq,
            looping,
            byte_len,
        } => {
            // Load waveform index 2 (default used by `1a14: push 2 x4; call 1a66`)
            let wave_off = disc.wave_file_offset.saturating_add(2 * 16);
            if let Some(slice) = rom.get(wave_off..wave_off + 16) {
                let mut wave = [0u8; 16];
                wave.copy_from_slice(slice);
                sink.load_wave(0, 0, &wave);
            }
            sink.write_port(0, 0x90, 0x0f);
            sink.write_port(0, 0x91, 0x0f);
            sink.write_port(0, 0x88, 0x00);
            sink.push_waves(0);

            let cycles_per_tick = u64::from(htmr_freq.max(1)).saturating_mul(CYCLES_PER_SCANLINE);
            let mut cycle = 0u64;
            let mut pos = 0usize;

            while cycle < max_cycles && !sink.is_full() {
                if pos + 1 >= byte_len {
                    if looping && byte_len >= 2 {
                        pos = 0;
                    } else {
                        sink.write_port(cycle, 0x88, 0x00);
                        break;
                    }
                }
                let Some(&note) = rom.get(track.file_offset + pos) else {
                    break;
                };
                let Some(&dur) = rom.get(track.file_offset + pos + 1) else {
                    break;
                };
                if note == 0xff || dur == 0xff {
                    if looping && pos > 0 {
                        pos = 0;
                        continue;
                    }
                    sink.write_port(cycle, 0x88, 0x00);
                    break;
                }

                if note == 0x1f {
                    sink.write_port(cycle, 0x88, 0x00);
                } else if let Some(pitch) =
                    read_u16_le(rom, disc.pitch_file_offset + usize::from(note) * 2)
                {
                    if pitch != 0 {
                        sink.write_pitch(cycle, 0, pitch);
                        sink.write_port(cycle, 0x88, 0x66);
                    }
                }

                let step_ticks = u64::from(dur.max(1)) * 2;
                cycle = cycle.saturating_add(step_ticks.saturating_mul(cycles_per_tick));
                pos += 2;
            }

            let total_cycles = cycle.min(max_cycles).max(cycles_per_tick);
            sink.finish_wav(total_cycles)
        }
        NoteDmaTrackKind::DmaPcm { byte_len } => {
            sink.write_port(0, 0x90, 0x22);
            sink.write_port(0, 0x94, 0x0f);
            sink.write_port(0, 0x91, 0x0f);
            sink.write_port(0, 0x89, 0x80);

            let mut cycle = 0u64;
            for i in 0..byte_len {
                if cycle >= max_cycles || sink.is_full() {
                    break;
                }
                let Some(&sample) = rom.get(track.file_offset + i) else {
                    break;
                };
                sink.write_port(cycle, 0x89, sample);
                cycle = cycle.saturating_add(SDMA_CYCLES_PER_SAMPLE);
            }
            sink.write_port(cycle, 0x89, 0x80);
            let total_cycles = cycle.min(max_cycles).max(SDMA_CYCLES_PER_SAMPLE * 64);
            sink.finish_wav(total_cycles)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_dma_psg_discover_and_render_synthetic() {
        let mut rom = vec![0u8; 0x30000];
        // Layout: 0x00000 = seg 0xD000, 0x10000 = seg 0xE000, 0x20000 = seg 0xF000
        // Driver at 0x2194c (f000:194c), call_seg = 0xf172 (fo = 0x21720)
        let sig = 0x2194c;
        rom[sig..sig + DRIVER_SIG.len()].copy_from_slice(&DRIVER_SIG);
        // Pitch segment = 0xE001 (fo = 0x10010), wave segment = 0xE00e (fo = 0x100e0)
        rom[sig + 13..sig + 15].copy_from_slice(&0xe001u16.to_le_bytes());
        rom[sig + 0x130..sig + 0x135].copy_from_slice(&[0xc7, 0x46, 0xfc, 0x0e, 0xe0]);
        // ISR install before sig: c7 47 06 72 f1
        rom[sig - 0xd5..sig - 0xd0].copy_from_slice(&[0xc7, 0x47, 0x06, 0x72, 0xf1]);

        // Pitch table at 0x10010: note 0 -> 0x0400, note 2 -> 0x0500
        rom[0x10010..0x10012].copy_from_slice(&0x0400u16.to_le_bytes());
        rom[0x10014..0x10016].copy_from_slice(&0x0500u16.to_le_bytes());
        // Wave 2 at 0x100e0 + 32
        rom[0x10100..0x10108].fill(0x00);
        rom[0x10108..0x10110].fill(0xff);

        // Bank 0 (0x00000): call site at 0x00020 to f172:02c2 (sig + 0x96 - 0x21720 = 0x02c2)
        // Song data at 0x01000 (seg 0x2100, off 0x0000)
        let c = 0x00020;
        rom[c - 23..c + 5].copy_from_slice(&[
            0x68, 0x80, 0x00, // push 0x0080 (htmr_freq)
            0x6a, 0x01, // push 1 (loop)
            0x68, 0x00, 0x21, 0x68, 0x00, 0x00, // ch3
            0x68, 0x00, 0x21, 0x68, 0x00, 0x00, // ch2
            0x68, 0x00, 0x21, 0x68, 0x00, 0x00, // ch1 (seg 0x2100, off 0x0000)
            0x9a, 0xc2, 0x02, 0x72, 0xf1, // call f172:02c2
        ]);
        rom[0x01000..0x01006].copy_from_slice(&[0x00, 0x04, 0x02, 0x04, 0xff, 0xff]);

        let disc = discover_note_dma_psg(&rom).expect("discover note_dma_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_note_dma_track_wav(&rom, &disc, 0, 1.0).expect("render wav");
        assert!(wav.len() > 44);
        let (samples, _) = wav[44..].as_chunks::<2>();
        let peak = samples
            .iter()
            .map(|b| i16::from_le_bytes(*b).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible output, peak={peak}");
    }
}
