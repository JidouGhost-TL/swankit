#![forbid(unsafe_code)]
//! 4-channel 4-bit Wave-RAM PCM streaming driver discovery and bounded WAV synthesis.
//!
//! Recognizes a 16-scanline HBlank-driven Wave-RAM PCM streaming engine that sets
//! all four PSG channels to pitch `0x0700` (12 kHz sample clock) and ping-pongs
//! 8-byte (16 packed 4-bit sample) chunks from banked ROM into each channel's
//! 16-byte Wave RAM buffer. Sequences consist of 16-bit `(beats, sample_idx)`
//! words referencing 8-byte sample descriptors `(len24, addr16, bank8, vol8)`.

use crate::drivers::common::{find_subslice, linear_seg_to_file_offset, read_u16_le, PsgEventSink};
use crate::hardware::CPU_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack};
use formatkit_core::{Error, Result};

/// Unique Wave-RAM streaming initializer bytes:
/// `mov ax, 45000 (0xafc8); mov [0x07e6], ax; mov al, 0x88; mov cx, 0x40; mov [si], ax; inc si; loop`
const DRIVER_SIG: [u8; 16] = [
    0xb8, 0xc8, 0xaf, 0xa3, 0xe6, 0x07, 0xb0, 0x88, 0xb9, 0x40, 0x00, 0x89, 0x04, 0x46, 0xe2, 0xfb,
];

/// Cycles per 16-scanline HBlank timer tick (`16 * 256 = 4096`, 750 Hz).
const CYCLES_PER_WAVE_TICK: u64 = 4096;
/// Beat-to-tick numerator constant (`DAT_ram_0000_07e6 = 45000`).
const BEAT_NUMERATOR: u32 = 45_000;
const MAX_TRACKS: usize = 64;

#[derive(Debug, Clone)]
pub struct WaveStreamTrack {
    pub index: usize,
    pub sample_table_seg: u16,
    pub sample_table_off: u16,
    pub bpm: u16,
    pub seq_seg: u16,
    pub ch0_off: u16,
    pub ch1_off: Option<u16>,
    pub file_offset: usize,
}

#[derive(Debug, Clone)]
pub struct WaveStreamDiscovery {
    pub driver_file_offset: usize,
    pub tracks: Vec<WaveStreamTrack>,
}

impl WaveStreamDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let channels = if t.ch1_off.is_some() {
                    vec![0, 1]
                } else {
                    vec![0]
                };
                DiscoveredTrack {
                    index: i,
                    name: format!("BGM {:02}", i + 1),
                    offset: t.file_offset,
                    first_track: t.index as u16,
                    track_count: channels.len() as u16,
                    channels,
                    estimated_seconds: 30.0,
                    kind: "bgm".to_owned(),
                }
            })
            .collect()
    }
}

fn seq_has_valid_sample(
    rom: &[u8],
    seq_seg_base: usize,
    seq_off: u16,
    tbl_seg_base: usize,
    tbl_off: u16,
) -> bool {
    let base = seq_seg_base.saturating_add(usize::from(seq_off));
    for step in 0..32 {
        let Some(word) = read_u16_le(rom, base + step * 2) else {
            return false;
        };
        if word == 0xffff {
            return false;
        }
        let sample_idx = (word >> 8) as usize;
        if sample_idx == 0xff {
            continue;
        }
        let desc_off = tbl_seg_base
            .saturating_add(usize::from(tbl_off))
            .saturating_add(sample_idx * 8);
        if let Some(len_lo) = read_u16_le(rom, desc_off) {
            let len_hi = *rom.get(desc_off + 2).unwrap_or(&0);
            let len = u32::from(len_lo) | (u32::from(len_hi) << 16);
            if len > 0 && len < 0x10000 {
                return true;
            }
        }
    }
    false
}

/// Discover a 4-channel 4-bit Wave-RAM PCM streaming driver in `rom`.
pub fn discover_wave_stream_pcm(rom: &[u8]) -> Result<WaveStreamDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for wave-stream PCM driver".into(),
        ));
    }

    let mut search_from = 0usize;
    while let Some(rel) = find_subslice(&rom[search_from..], &DRIVER_SIG) {
        let sig_pos = search_from + rel;
        search_from = sig_pos + 1;

        // Compute the driver's linear segment (`0x4000` in standard layout) and
        // locate far calls to `set_sample_table` (`+0xbf` from `2f05`, i.e. `2fc4`),
        // `set_bpm` (`2fde`), and `set_seq` (`301b`).
        let mut sample_tables: Vec<(usize, u16, u16, u16)> = Vec::new();
        let mut tracks = Vec::new();

        // Find all `push imm16; push imm16; call far 4000:2fc4` (sample table setup)
        // followed optionally by `push imm16; call far 4000:2fde` (BPM setup).
        let call_2fc4 = [0x9au8, 0xc4, 0x2f, 0x00, 0x40];
        let call_2fde = [0x9au8, 0xde, 0x2f, 0x00, 0x40];
        let call_301b = [0x9au8, 0x1b, 0x30, 0x00, 0x40];

        let mut p = 0usize;
        while let Some(r) = find_subslice(&rom[p..], &call_2fc4) {
            let pos = p + r;
            p = pos + 1;
            if pos >= 6 && rom[pos - 6] == 0x68 && rom[pos - 3] == 0x68 {
                let tbl_off = read_u16_le(rom, pos - 5).unwrap_or(0);
                let tbl_seg = read_u16_le(rom, pos - 2).unwrap_or(0);
                let mut bpm = 0x61u16;
                if let Some(br) =
                    find_subslice(&rom[pos + 5..(pos + 24).min(rom.len())], &call_2fde)
                {
                    let bpos = pos + 5 + br;
                    if bpos >= 2 && rom[bpos - 2] == 0x6a {
                        bpm = u16::from(rom[bpos - 1]);
                    } else if bpos >= 3 && rom[bpos - 3] == 0x68 {
                        bpm = read_u16_le(rom, bpos - 2).unwrap_or(0x61);
                    }
                }
                if bpm == 0 {
                    bpm = 0x61;
                }
                if linear_seg_to_file_offset(rom.len(), tbl_seg).is_some() {
                    sample_tables.push((pos, tbl_seg, tbl_off, bpm));
                }
            }
        }

        if sample_tables.is_empty() {
            continue;
        }

        // Scan `call far 4000:301b` pairs (`push 0x0740; push off0; push seg0; call 301b`).
        let mut seen_pairs = Vec::new();
        let mut s = 0usize;
        while let Some(r) = find_subslice(&rom[s..], &call_301b) {
            let pos = s + r;
            s = pos + 1;
            if tracks.len() >= MAX_TRACKS {
                break;
            }
            if pos < 9
                || rom[pos - 9..pos - 6] != [0x68, 0x40, 0x07]
                || rom[pos - 6] != 0x68
                || rom[pos - 3] != 0x68
            {
                continue;
            }
            let ch0_off = read_u16_le(rom, pos - 5).unwrap_or(0);
            let seq_seg = read_u16_le(rom, pos - 2).unwrap_or(0);
            let Some(seq_seg_base) = linear_seg_to_file_offset(rom.len(), seq_seg) else {
                continue;
            };

            let mut ch1_off = None;
            let next_end = (pos + 28).min(rom.len());
            if let Some(r2) = find_subslice(&rom[pos + 5..next_end], &call_301b) {
                let pos2 = pos + 5 + r2;
                if pos2 >= 9
                    && rom[pos2 - 9..pos2 - 6] == [0x68, 0x68, 0x07]
                    && rom[pos2 - 6] == 0x68
                    && rom[pos2 - 3] == 0x68
                {
                    ch1_off = read_u16_le(rom, pos2 - 5);
                }
            }

            if seen_pairs.contains(&(seq_seg, ch0_off, ch1_off)) {
                continue;
            }

            // Pick the closest preceding sample table (or the first one if none precedes).
            let &(_, tbl_seg, tbl_off, bpm) = sample_tables
                .iter()
                .rev()
                .find(|&&(tpos, _, _, _)| tpos < pos)
                .unwrap_or(&sample_tables[0]);
            let Some(tbl_seg_base) = linear_seg_to_file_offset(rom.len(), tbl_seg) else {
                continue;
            };

            if !seq_has_valid_sample(rom, seq_seg_base, ch0_off, tbl_seg_base, tbl_off) {
                continue;
            }

            seen_pairs.push((seq_seg, ch0_off, ch1_off));
            let idx = tracks.len();
            tracks.push(WaveStreamTrack {
                index: idx,
                sample_table_seg: tbl_seg,
                sample_table_off: tbl_off,
                bpm,
                seq_seg,
                ch0_off,
                ch1_off,
                file_offset: seq_seg_base.saturating_add(usize::from(ch0_off)),
            });
        }

        if !tracks.is_empty() {
            return Ok(WaveStreamDiscovery {
                driver_file_offset: sig_pos,
                tracks,
            });
        }
    }

    Err(Error::Malformed("wave-stream PCM driver not found".into()))
}

#[derive(Default)]
struct StreamChannel {
    active: bool,
    seq_start: u16,
    seq_pc: u16,
    beat_ticks: u32,
    beat_rem: u32,
    sample_rem: u32,
    sample_addr: u16,
    sample_bank: u8,
    vol: u8,
}

fn copy_sample_chunk(rom: &[u8], nbanks: usize, bank: u8, addr: u16, dst: &mut [u8]) {
    if nbanks == 0 || dst.len() < 8 {
        dst.fill(0x88);
        return;
    }
    let bank_base = (usize::from(bank) % nbanks) * 0x10000;
    let start = bank_base + usize::from(addr);
    if let Some(src) = rom.get(start..start + 8) {
        dst[..8].copy_from_slice(src);
    } else {
        dst[..8].fill(0x88);
    }
}

/// Synthesize one discovered wave-stream PCM track to a bounded 24 kHz stereo WAV.
pub fn render_wave_stream_track_wav(
    rom: &[u8],
    disc: &WaveStreamDiscovery,
    track_index: usize,
    seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc
        .tracks
        .get(track_index)
        .ok_or_else(|| Error::Malformed("wave-stream track index out of range".into()))?;
    let seq_base = linear_seg_to_file_offset(rom.len(), track.seq_seg)
        .ok_or_else(|| Error::Malformed("invalid sequence segment".into()))?;
    let tbl_base = linear_seg_to_file_offset(rom.len(), track.sample_table_seg)
        .ok_or_else(|| Error::Malformed("invalid sample table segment".into()))?;
    let nbanks = rom.len() / 0x10000;
    let bpm_div = u32::from(track.bpm.max(1)) << 4;

    let clamped_sec = clamp_render_seconds(seconds);
    let max_ticks = (((f64::from(clamped_sec) * f64::from(CPU_HZ)) / CYCLES_PER_WAVE_TICK as f64)
        .round() as usize)
        .clamp(1, 60_000);

    let mut sink = PsgEventSink::new();
    sink.wave_ram.fill(0x88);
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sink.write_pitch(0, ch, 0x0700);
        sink.write_port(0, 0x88 + ch, 0x00);
    }
    sink.push_waves(0);

    let mut chs = [StreamChannel::default(), StreamChannel::default()];
    chs[0] = StreamChannel {
        active: true,
        seq_start: track.ch0_off,
        seq_pc: track.ch0_off,
        beat_ticks: 1,
        ..StreamChannel::default()
    };
    if let Some(off1) = track.ch1_off {
        chs[1] = StreamChannel {
            active: true,
            seq_start: off1,
            seq_pc: off1,
            beat_ticks: 1,
            ..StreamChannel::default()
        };
    }

    let mut last_vol = [0u8; 2];
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(CYCLES_PER_WAVE_TICK);
        let half_off = (tick & 1) * 8;
        let mut wave_changed = false;

        for (ch_idx, ch) in chs.iter_mut().enumerate() {
            if !ch.active {
                continue;
            }
            let dst_base = ch_idx * 16 + half_off;

            ch.beat_ticks = ch.beat_ticks.saturating_sub(1);
            if ch.beat_ticks == 0 {
                // Fetch next (beats, sample_idx) word; loop on 0xFFFF.
                let mut fetched = false;
                for _ in 0..8 {
                    let pos = seq_base.saturating_add(usize::from(ch.seq_pc));
                    let Some(word) = read_u16_le(rom, pos) else {
                        ch.active = false;
                        break;
                    };
                    if word == 0xffff {
                        ch.seq_pc = ch.seq_start;
                        continue;
                    }
                    ch.seq_pc = ch.seq_pc.wrapping_add(2);
                    let beats = u32::from(word & 0xff);
                    let num = beats
                        .saturating_mul(BEAT_NUMERATOR)
                        .saturating_add(ch.beat_rem);
                    ch.beat_ticks = (num / bpm_div).max(1);
                    ch.beat_rem = num % bpm_div;

                    let sample_idx = (word >> 8) as u8;
                    if sample_idx != 0xff {
                        let desc_off = tbl_base
                            .saturating_add(usize::from(track.sample_table_off))
                            .saturating_add(usize::from(sample_idx) * 8);
                        if let (Some(len_lo), Some(addr), Some(bv)) = (
                            read_u16_le(rom, desc_off),
                            read_u16_le(rom, desc_off + 4),
                            read_u16_le(rom, desc_off + 6),
                        ) {
                            let len_hi = *rom.get(desc_off + 2).unwrap_or(&0);
                            ch.sample_rem = u32::from(len_lo) | (u32::from(len_hi) << 16);
                            ch.sample_addr = addr;
                            ch.sample_bank = (bv & 0xff) as u8;
                            ch.vol = (bv >> 8) as u8;
                            if ch.vol != last_vol[ch_idx] {
                                last_vol[ch_idx] = ch.vol;
                                sink.write_port(cycle, 0x88 + ch_idx as u8, ch.vol);
                            }
                            if ch.sample_rem > 0 {
                                copy_sample_chunk(
                                    rom,
                                    nbanks,
                                    ch.sample_bank,
                                    ch.sample_addr,
                                    &mut sink.wave_ram[dst_base..dst_base + 8],
                                );
                                wave_changed = true;
                            }
                        }
                    }
                    fetched = true;
                    break;
                }
                if fetched {
                    continue;
                }
            }

            if ch.sample_rem > 0 {
                ch.sample_rem -= 1;
                if ch.sample_rem == 0 {
                    sink.wave_ram[dst_base..dst_base + 8].fill(0x88);
                    wave_changed = true;
                } else {
                    let (next_addr, wrap) = ch.sample_addr.overflowing_add(8);
                    ch.sample_addr = next_addr;
                    if wrap {
                        ch.sample_bank = ch.sample_bank.wrapping_add(1);
                    }
                    copy_sample_chunk(
                        rom,
                        nbanks,
                        ch.sample_bank,
                        ch.sample_addr,
                        &mut sink.wave_ram[dst_base..dst_base + 8],
                    );
                    wave_changed = true;
                }
            }
        }

        if wave_changed {
            sink.push_waves(cycle);
        }
        simulated_ticks = tick + 1;
    }

    let total_cycles = (simulated_ticks as u64).saturating_mul(CYCLES_PER_WAVE_TICK);
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave_stream_pcm_discover_and_render_synthetic() {
        let mut rom = vec![0u8; 0x30000];
        // Driver signature at 0x02f05 (seg 0xD000)
        rom[0x2f05..0x2f05 + DRIVER_SIG.len()].copy_from_slice(&DRIVER_SIG);
        // Bank 0 (0x00000): 4-bit alternating square-ish PCM sample (0x0f, 0xf0)
        for (i, b) in rom.iter_mut().enumerate().take(256) {
            *b = if (i & 4) == 0 { 0x00 } else { 0xff };
        }
        // Segment 0xE000 -> file offset 0x10000: sample table at 0x0100, seq at 0x0200
        let seg_base = 0x10000;
        // Sample 0 descriptor at 0x0100: len=32 chunks, addr=0x0000, bank=0x00, vol=0xff
        rom[seg_base + 0x100..seg_base + 0x108].copy_from_slice(&[32, 0, 0, 0, 0, 0, 0, 0xff]);
        // Seq 0 at 0x0200: 16 beats of sample 0, then 0xffff loop
        rom[seg_base + 0x200..seg_base + 0x204].copy_from_slice(&[16, 0, 0xff, 0xff]);
        // Call site at 0x10300: push 0x0100; push 0xe000; call 4000:2fc4; push 0x60; call 4000:2fde
        let c = seg_base + 0x300;
        rom[c..c + 18].copy_from_slice(&[
            0x68, 0x00, 0x01, 0x68, 0x00, 0xe0, 0x9a, 0xc4, 0x2f, 0x00, 0x40, 0x6a, 0x60, 0x9a,
            0xde, 0x2f, 0x00, 0x40,
        ]);
        // Call site at 0x10320: push 0x0740; push 0x0200; push 0xe000; call 4000:301b
        let c2 = seg_base + 0x320;
        rom[c2..c2 + 14].copy_from_slice(&[
            0x68, 0x40, 0x07, 0x68, 0x00, 0x02, 0x68, 0x00, 0xe0, 0x9a, 0x1b, 0x30, 0x00, 0x40,
        ]);

        let disc = discover_wave_stream_pcm(&rom).expect("discover wave_stream_pcm");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_wave_stream_track_wav(&rom, &disc, 0, 1.0).expect("render wav");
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
