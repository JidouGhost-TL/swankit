#![forbid(unsafe_code)]
//! 8-slot flag-driven bytecode PSG driver discovery and bounded WAV synthesis.
//!
//! Recognizes an 8-slot (4 BGM + 4 SFX) VBlank-driven PSG sequencer living in
//! a 64 KiB ROM segment. Bytecode streams combine note/rest bytes (`0x00..=0x7F`),
//! table-indexed durations (`0x80..=0x9F`), inline durations (`0xA0..=0xDF`),
//! and `0xE0..=0xFF` jump-table commands (volume envelopes, pitch LFO, tremolo,
//! waveforms, portamento, sweep, noise, calls, and nested loops).

use crate::drivers::common::{find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Unique sequence-fetcher prologue at offset `0x043E` in the driver segment:
/// `mov ax, [bx+2]; mov si, ax; mov al, cs:[si]; mov ah, 0; cmp al, 0x80; jae +4; call`
const DRIVER_SIG: [u8; 15] = [
    0x8b, 0x47, 0x02, 0x8b, 0xf0, 0x2e, 0x8a, 0x04, 0xb4, 0x00, 0x3c, 0x80, 0x73, 0x04, 0xe8,
];

const MAX_TRACKS: usize = 128;
const MAX_OPS_PER_TICK: usize = 256;
const SILENCE_TAIL_TICKS: usize = 15;

#[derive(Debug, Clone)]
pub struct FlagPsgTrack {
    pub index: usize,
    pub header_offset: u16,
    pub tempo_table: u16,
    pub slots: Vec<(u8, u16)>,
    pub is_bgm: bool,
}

#[derive(Debug, Clone)]
pub struct FlagPsgDiscovery {
    pub segment_file_offset: usize,
    pub song_table_off: u16,
    pub pitch_table_off: u16,
    pub vol_env_table_off: u16,
    pub lfo_table_off: u16,
    pub tracks: Vec<FlagPsgTrack>,
}

impl FlagPsgDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let (name, kind) = if t.is_bgm {
                    bgm_num += 1;
                    (format!("BGM {:02}", bgm_num), "bgm")
                } else {
                    sfx_num += 1;
                    (format!("SFX {:02}", sfx_num), "sfx")
                };
                let mut channels: Vec<u8> = t.slots.iter().map(|&(s, _)| s & 3).collect();
                channels.sort_unstable();
                channels.dedup();
                DiscoveredTrack {
                    index: i,
                    name,
                    offset: self
                        .segment_file_offset
                        .saturating_add(usize::from(t.header_offset)),
                    first_track: t.index as u16,
                    track_count: t.slots.len() as u16,
                    channels,
                    estimated_seconds: if t.is_bgm { 30.0 } else { 4.0 },
                    kind: kind.to_owned(),
                }
            })
            .collect()
    }
}

fn slot_has_audible_note(seg: &[u8], start: u16) -> bool {
    let mut pc = usize::from(start);
    for _ in 0..64 {
        let Some(&op) = seg.get(pc) else {
            return false;
        };
        if op == 0xff {
            return false;
        }
        if op < 0x80 {
            if op != 0 {
                return true;
            }
            pc += 1;
        } else if op < 0xe0 {
            pc += 1;
        } else {
            pc = match op {
                0xe0 | 0xe3 | 0xe5 | 0xe6 | 0xec | 0xed | 0xfd => pc.saturating_add(2),
                0xe2 | 0xe4 | 0xe8 | 0xe9 => pc.saturating_add(3),
                0xe7 => pc.saturating_add(5),
                0xea | 0xeb | 0xee | 0xf3 | 0xf5 | 0xf6 | 0xfe => pc.saturating_add(1),
                _ => pc.saturating_add(1),
            };
        }
    }
    false
}

/// Discover an 8-slot flag-driven bytecode PSG driver in `rom`.
pub fn discover_flag_psg(rom: &[u8]) -> Result<FlagPsgDiscovery> {
    if rom.len() < 0x1000 {
        return Err(Error::Malformed("ROM too small for flag-PSG driver".into()));
    }

    let mut search_from = 0usize;
    while let Some(rel) = find_subslice(&rom[search_from..], &DRIVER_SIG) {
        let sig_pos = search_from + rel;
        search_from = sig_pos + 1;

        let Some(seg_base) = sig_pos.checked_sub(0x043e) else {
            continue;
        };
        let seg = &rom[seg_base..(seg_base + 0x10000).min(rom.len())];
        if seg.len() < 0x0a00 {
            continue;
        }

        // Extract table offsets from the driver code (falling back to canonical defaults).
        let song_table_off = 0x07f0u16;
        let pitch_table_off = 0x0669u16;
        let vol_env_table_off = if seg.get(0x04dd) == Some(&0x05) {
            read_u16_le(seg, 0x04de).unwrap_or(0x09e4)
        } else {
            0x09e4
        };
        let lfo_table_off = if seg.get(0x05a3) == Some(&0x05) {
            read_u16_le(seg, 0x05a4).unwrap_or(0x083a)
        } else {
            0x083a
        };

        let mut tracks = Vec::new();
        for idx in 0..MAX_TRACKS {
            let Some(hdr_off) = read_u16_le(seg, usize::from(song_table_off) + idx * 2) else {
                break;
            };
            if hdr_off == 0 || usize::from(hdr_off) + 2 >= seg.len() {
                break;
            }
            let Some(tempo_tbl) = read_u16_le(seg, usize::from(hdr_off)) else {
                break;
            };
            if tempo_tbl == 0xffff {
                continue;
            }
            if usize::from(tempo_tbl) + 32 > seg.len() {
                break;
            }
            let mut slots = Vec::new();
            let mut p = usize::from(hdr_off) + 2;
            let mut valid = true;
            for _ in 0..16 {
                if slots.len() >= 8 {
                    break;
                }
                let Some(&ch_slot) = seg.get(p) else {
                    valid = false;
                    break;
                };
                if ch_slot == 0xff {
                    break;
                }
                if ch_slot >= 8 {
                    valid = false;
                    break;
                }
                let Some(seq_ptr) = read_u16_le(seg, p + 1) else {
                    valid = false;
                    break;
                };
                if usize::from(seq_ptr) >= seg.len() {
                    valid = false;
                    break;
                }
                if slot_has_audible_note(seg, seq_ptr) {
                    slots.push((ch_slot, seq_ptr));
                }
                p += 3;
            }
            if !valid {
                break;
            }
            if !slots.is_empty() {
                let is_bgm = slots.iter().any(|&(s, _)| s >= 4);
                tracks.push(FlagPsgTrack {
                    index: idx,
                    header_offset: hdr_off,
                    tempo_table: tempo_tbl,
                    slots,
                    is_bgm,
                });
            }
        }

        if !tracks.is_empty() {
            return Ok(FlagPsgDiscovery {
                segment_file_offset: seg_base,
                song_table_off,
                pitch_table_off,
                vol_env_table_off,
                lfo_table_off,
                tracks,
            });
        }
    }

    Err(Error::Malformed("flag-PSG driver not found".into()))
}

#[derive(Default, Clone)]
struct SlotState {
    active: bool,
    flags: u16,
    pc: u16,
    tempo_tbl: u16,
    dur: u16,
    dur_reload: u16,
    vol_env_ptr: u16,
    vol_env_idx: u8,
    vol_env_cnt: u8,
    vol_env_val: u8,
    pitch_lfo_ptr: u16,
    pitch_lfo_idx: u8,
    pitch_lfo_cnt: u8,
    pitch_lfo_val: i8,
    trem_ptr: u16,
    trem_idx: u8,
    trem_cnt: u8,
    trem_val: i8,
    ch_vol: u8,
    detune: i8,
    transpose: i8,
    base_pitch: u16,
    sweep_val: u8,
    sweep_time: u8,
    wave_ptr: u16,
    porta_frac_step: u16,
    porta_int_step: i16,
    porta_frac: u16,
    porta_int: i16,
    call_stack: Vec<u16>,
    loop_stack: Vec<(u16, u8)>,
}

fn scale_nibble(ch_nib: u8, env_val: u8, trem: i8) -> u8 {
    if env_val == 0 {
        return 0;
    }
    let adj = i16::from(env_val) + i16::from(trem);
    if adj <= 0 {
        return 0;
    }
    let clamped = (adj as u16).min(15);
    let prod = u16::from(ch_nib & 0x0f) * clamped;
    let q = prod / 15;
    let r = prod % 15;
    let rounded = if r >= 8 { q + 1 } else { q };
    (rounded as u8).min(15)
}

fn step_envelope_table(seg: &[u8], base: u16, idx: &mut u8) -> (u8, u8) {
    let mut cur = *idx;
    for _ in 0..8 {
        let off = usize::from(base).saturating_add(usize::from(cur));
        let delay = *seg.get(off).unwrap_or(&0);
        let val = *seg.get(off + 1).unwrap_or(&0);
        if delay == 0xff {
            cur = val;
            continue;
        }
        *idx = cur.wrapping_add(2);
        return (delay, val);
    }
    (0, 0)
}

/// Synthesize one discovered flag-PSG track to a bounded 24 kHz stereo WAV.
pub fn render_flag_psg_track_wav(
    rom: &[u8],
    disc: &FlagPsgDiscovery,
    track_index: usize,
    seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc
        .tracks
        .get(track_index)
        .ok_or_else(|| Error::Malformed("flag-PSG track index out of range".into()))?;
    let seg_end = disc
        .segment_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seg = rom
        .get(disc.segment_file_offset..seg_end)
        .ok_or_else(|| Error::Malformed("flag-PSG segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(seconds);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x00);
    sink.write_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0x00);
    }
    sink.push_waves(0);

    let mut slots: [SlotState; 4] = std::array::from_fn(|_| SlotState {
        ch_vol: 0xff,
        vol_env_val: 0x0f,
        ..SlotState::default()
    });
    for &(slot_id, seq_ptr) in &track.slots {
        let hw = usize::from(slot_id & 3);
        slots[hw] = SlotState {
            active: true,
            flags: 1,
            pc: seq_ptr,
            tempo_tbl: track.tempo_table,
            dur: 0,
            dur_reload: 0,
            ch_vol: 0xff,
            vol_env_val: 0x0f,
            ..SlotState::default()
        };
    }

    let mut last_vol = [0u8; 4];
    let mut last_ctrl = 0u8;
    let mut idle_ticks = 0usize;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        let mut any_active = false;

        for (ch_idx, s) in slots.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            any_active = true;

            if s.flags & 4 == 0 {
                if s.vol_env_cnt != 0 && s.vol_env_ptr != 0 {
                    s.vol_env_cnt -= 1;
                    if s.vol_env_cnt == 0 {
                        let (d, v) = step_envelope_table(seg, s.vol_env_ptr, &mut s.vol_env_idx);
                        s.vol_env_cnt = d;
                        s.vol_env_val = v;
                        s.flags |= 0x4000;
                    }
                }
                if s.pitch_lfo_ptr != 0 && s.pitch_lfo_cnt != 0 {
                    s.pitch_lfo_cnt -= 1;
                    if s.pitch_lfo_cnt == 0 {
                        let (d, v) =
                            step_envelope_table(seg, s.pitch_lfo_ptr, &mut s.pitch_lfo_idx);
                        s.pitch_lfo_cnt = d;
                        s.pitch_lfo_val = v as i8;
                        s.flags |= 0x8000;
                    }
                }
                if s.trem_ptr != 0 && s.trem_cnt != 0 {
                    s.trem_cnt -= 1;
                    if s.trem_cnt == 0 {
                        let (d, v) = step_envelope_table(seg, s.trem_ptr, &mut s.trem_idx);
                        s.trem_cnt = d;
                        s.trem_val = v as i8;
                        s.flags |= 0x4000;
                    }
                }
            }

            if s.dur == 0 || {
                s.dur -= 1;
                s.dur == 0
            } {
                s.porta_frac_step = 0;
                s.porta_int_step = 0;
                s.porta_frac = 0;
                s.porta_int = 0;
                s.dur = 0;

                for _ in 0..MAX_OPS_PER_TICK {
                    let Some(&op) = seg.get(usize::from(s.pc)) else {
                        s.active = false;
                        break;
                    };
                    if op < 0x80 {
                        // Note or rest (0x00)
                        if op == 0 {
                            s.flags |= 0x4004;
                        } else {
                            s.flags |= 0x8000;
                            s.flags &= !4;
                            if s.flags & 0x80 != 0 {
                                s.base_pitch = u16::from(op.wrapping_sub(1));
                            } else {
                                let note_idx = (op.wrapping_add(s.transpose as u8)) & 0x3f;
                                if note_idx != 0 {
                                    let poff = usize::from(disc.pitch_table_off)
                                        + usize::from(note_idx) * 2;
                                    s.base_pitch = read_u16_le(seg, poff).unwrap_or(0);
                                    if s.pitch_lfo_ptr != 0 {
                                        let base = usize::from(s.pitch_lfo_ptr);
                                        s.pitch_lfo_cnt = *seg.get(base).unwrap_or(&0);
                                        s.pitch_lfo_val = *seg.get(base + 1).unwrap_or(&0) as i8;
                                        s.pitch_lfo_idx = 2;
                                        s.flags |= 0x8000;
                                    }
                                    if s.trem_ptr != 0 {
                                        let base = usize::from(s.trem_ptr);
                                        s.trem_cnt = *seg.get(base).unwrap_or(&0);
                                        s.trem_val = *seg.get(base + 1).unwrap_or(&0) as i8;
                                        s.trem_idx = 2;
                                        s.flags |= 0x4000;
                                    }
                                }
                            }
                            if s.flags & 8 == 0 && s.vol_env_ptr != 0 {
                                let base = usize::from(s.vol_env_ptr);
                                s.vol_env_cnt = *seg.get(base).unwrap_or(&0);
                                s.vol_env_val = *seg.get(base + 1).unwrap_or(&0x0f);
                                s.vol_env_idx = 2;
                                s.flags |= 0x4000;
                            }
                        }
                        s.pc = s.pc.wrapping_add(1);
                        s.flags &= !8;
                        s.dur = s.dur_reload;
                        break;
                    } else if op < 0xa0 {
                        let idx = usize::from(op & 0x1f);
                        let add = u16::from(
                            *seg.get(usize::from(s.tempo_tbl).saturating_add(idx))
                                .unwrap_or(&1),
                        );
                        s.dur = s.dur.wrapping_add(add);
                        s.dur_reload = s.dur;
                        s.pc = s.pc.wrapping_add(1);
                    } else if op < 0xe0 {
                        let add = u16::from(op & 0x1f);
                        s.dur = s.dur.wrapping_add(add);
                        s.dur_reload = s.dur;
                        s.pc = s.pc.wrapping_add(1);
                    } else {
                        let pc = usize::from(s.pc);
                        match op {
                            0xe0 => {
                                let idx = usize::from(*seg.get(pc + 1).unwrap_or(&0));
                                s.vol_env_ptr = read_u16_le(
                                    seg,
                                    usize::from(disc.vol_env_table_off) + idx * 2,
                                )
                                .unwrap_or(0);
                                s.vol_env_idx = 0;
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xe2 => {
                                s.wave_ptr = read_u16_le(seg, pc + 1).unwrap_or(0);
                                s.flags |= 0x2000;
                                s.pc = s.pc.wrapping_add(3);
                            }
                            0xe3 => {
                                s.ch_vol = *seg.get(pc + 1).unwrap_or(&0xff);
                                s.flags |= 0x4000;
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xe4 => {
                                s.sweep_time = *seg.get(pc + 1).unwrap_or(&0);
                                s.sweep_val = *seg.get(pc + 2).unwrap_or(&0);
                                s.flags |= 0x4040;
                                s.pc = s.pc.wrapping_add(3);
                            }
                            0xe5 => {
                                s.detune = *seg.get(pc + 1).unwrap_or(&0) as i8;
                                s.flags |= 0x4000;
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xe6 => {
                                s.transpose = *seg.get(pc + 1).unwrap_or(&0) as i8;
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xe7 => {
                                s.porta_frac_step = read_u16_le(seg, pc + 1).unwrap_or(0);
                                s.porta_int_step = read_u16_le(seg, pc + 3).unwrap_or(0) as i16;
                                s.pc = s.pc.wrapping_add(5);
                            }
                            0xe8 => {
                                s.pc = read_u16_le(seg, pc + 1).unwrap_or(s.pc.wrapping_add(3));
                            }
                            0xe9 => {
                                let target = read_u16_le(seg, pc + 1).unwrap_or(s.pc);
                                if s.call_stack.len() < 16 {
                                    s.call_stack.push(s.pc.wrapping_add(3));
                                }
                                s.pc = target;
                            }
                            0xea => {
                                if let Some(ret) = s.call_stack.pop() {
                                    s.pc = ret;
                                } else {
                                    s.active = false;
                                    break;
                                }
                            }
                            0xeb => {
                                if s.loop_stack.len() < 16 {
                                    s.loop_stack.push((s.pc.wrapping_add(1), 0));
                                }
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xec => {
                                let count = *seg.get(pc + 1).unwrap_or(&0);
                                if let Some((start_pc, iter)) = s.loop_stack.last_mut() {
                                    if count == 0 {
                                        s.pc = *start_pc;
                                    } else if *iter == count.wrapping_sub(1) {
                                        s.loop_stack.pop();
                                        s.pc = s.pc.wrapping_add(2);
                                    } else {
                                        *iter = iter.wrapping_add(1);
                                        s.pc = *start_pc;
                                    }
                                } else {
                                    s.pc = s.pc.wrapping_add(2);
                                }
                            }
                            0xed => {
                                let idx = usize::from(*seg.get(pc + 1).unwrap_or(&0));
                                let ptr =
                                    read_u16_le(seg, usize::from(disc.lfo_table_off) + idx * 2)
                                        .unwrap_or(0);
                                s.pitch_lfo_ptr = ptr;
                                if ptr != 0 {
                                    let b = usize::from(ptr);
                                    s.pitch_lfo_cnt = (*seg.get(b).unwrap_or(&0)).wrapping_add(1);
                                    s.pitch_lfo_val = *seg.get(b + 1).unwrap_or(&0) as i8;
                                    s.pitch_lfo_idx = 2;
                                }
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xee => {
                                s.pitch_lfo_ptr = 0;
                                s.pitch_lfo_val = 0;
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xf3 => {
                                s.flags |= 8;
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xf5 => {
                                s.flags |= 0x80;
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xf6 => {
                                s.flags &= !0x80;
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xfd => {
                                let idx = usize::from(*seg.get(pc + 1).unwrap_or(&0));
                                let ptr =
                                    read_u16_le(seg, usize::from(disc.lfo_table_off) + idx * 2)
                                        .unwrap_or(0);
                                s.trem_ptr = ptr;
                                if ptr != 0 {
                                    let b = usize::from(ptr);
                                    s.trem_cnt = (*seg.get(b).unwrap_or(&0)).wrapping_add(1);
                                    s.trem_val = *seg.get(b + 1).unwrap_or(&0) as i8;
                                    s.trem_idx = 2;
                                }
                                s.pc = s.pc.wrapping_add(2);
                            }
                            0xfe => {
                                s.trem_ptr = 0;
                                s.trem_val = 0;
                                s.pc = s.pc.wrapping_add(1);
                            }
                            0xff => {
                                s.active = false;
                                if last_vol[ch_idx] != 0 {
                                    last_vol[ch_idx] = 0;
                                    sink.write_port(cycle, 0x88 + ch_idx as u8, 0);
                                }
                                break;
                            }
                            _ => {
                                s.pc = s.pc.wrapping_add(1);
                            }
                        }
                    }
                }
            }
        }

        // Compute SND_CTRL mask (bits 0..3 enable, bit 6 ch3 sweep, bit 7 ch4 noise).
        let mut ctrl = 0u8;
        for (ch_idx, s) in slots.iter().enumerate() {
            if s.active {
                ctrl |= 1 << ch_idx;
                if ch_idx == 2 && (s.flags & 0x40 != 0) {
                    ctrl |= 0x40;
                }
                if ch_idx == 3 && (s.flags & 0x80 != 0) {
                    ctrl |= 0x80;
                }
            }
        }
        if ctrl != last_ctrl {
            last_ctrl = ctrl;
            sink.write_port(cycle, 0x90, ctrl);
        }

        // Flush dirty wave, pitch, and volume registers.
        for (ch_idx, s) in slots.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            if s.flags & 0x2000 != 0 {
                s.flags &= !0x2000;
                let wp = usize::from(s.wave_ptr);
                if let Some(slice) = seg.get(wp..wp + 16) {
                    let mut wave = [0u8; 16];
                    wave.copy_from_slice(slice);
                    sink.load_wave(cycle, ch_idx as u8, &wave);
                }
            }
            if (s.flags & 0x8000 != 0) && (s.flags & 4 == 0) {
                s.flags &= !0x8000;
                if ch_idx == 3 && (s.flags & 0x80 != 0) {
                    sink.write_pitch(cycle, 3, 0x300);
                    sink.write_port(cycle, 0x8e, (s.base_pitch as u8) | 0x18);
                } else {
                    if ch_idx == 2 && (s.flags & 0x40 != 0) {
                        if s.sweep_val == 0 {
                            s.flags &= !0x40;
                        }
                        sink.write_port(cycle, 0x8c, s.sweep_val);
                        sink.write_port(cycle, 0x8d, s.sweep_time);
                    }
                    let delta = i32::from(s.pitch_lfo_val.wrapping_add(s.detune));
                    let p = (i32::from(s.base_pitch) + delta + i32::from(s.porta_int)) & 0x07ff;
                    sink.write_pitch(cycle, ch_idx as u8, p as u16);
                }
            }
            if s.flags & 0x4000 != 0 {
                s.flags &= !0x4000;
                let vol = if s.flags & 4 != 0 {
                    0
                } else {
                    let lo = scale_nibble(s.ch_vol & 0x0f, s.vol_env_val, s.trem_val);
                    let hi = scale_nibble(s.ch_vol >> 4, s.vol_env_val, s.trem_val);
                    (hi << 4) | lo
                };
                if last_vol[ch_idx] != vol {
                    last_vol[ch_idx] = vol;
                    sink.write_port(cycle, 0x88 + ch_idx as u8, vol);
                }
            }

            // Portamento step
            let (nf, carry) = s.porta_frac.overflowing_add(s.porta_frac_step);
            s.porta_frac = nf;
            s.porta_int = s
                .porta_int
                .wrapping_add(s.porta_int_step)
                .wrapping_add(i16::from(carry));
            if s.porta_int != 0 {
                s.flags |= 0x8000;
            }
        }

        simulated_ticks = tick + 1;
        if !any_active {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        } else {
            idle_ticks = 0;
        }
    }

    let total_cycles = (simulated_ticks as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_psg_discover_and_render_synthetic() {
        let mut rom = vec![0u8; 0x10000];
        // Place signature at 0x043e
        rom[0x043e..0x043e + DRIVER_SIG.len()].copy_from_slice(&DRIVER_SIG);
        // Pitch table at 0x0669: note 12 -> 0x0400, note 16 -> 0x0500
        rom[0x0669 + 12 * 2..0x0669 + 12 * 2 + 2].copy_from_slice(&0x0400u16.to_le_bytes());
        rom[0x0669 + 16 * 2..0x0669 + 16 * 2 + 2].copy_from_slice(&0x0500u16.to_le_bytes());
        // Tempo table at 0x0766: index 0 -> 10 ticks
        rom[0x0766] = 10;
        // Song table at 0x07f0: track 0 -> sentinel 0x0838 (0xffff), track 1 -> 0x1000
        rom[0x07f0..0x07f2].copy_from_slice(&0x0838u16.to_le_bytes());
        rom[0x0838..0x083a].copy_from_slice(&0xffffu16.to_le_bytes());
        rom[0x07f2..0x07f4].copy_from_slice(&0x1000u16.to_le_bytes());
        // Track 1 header at 0x1000: tempo_tbl=0x0766, slot 4 -> 0x1010, 0xff
        rom[0x1000..0x1002].copy_from_slice(&0x0766u16.to_le_bytes());
        rom[0x1002] = 4;
        rom[0x1003..0x1005].copy_from_slice(&0x1010u16.to_le_bytes());
        rom[0x1005] = 0xff;
        // Sequence at 0x1010: set vol 0xdd (e3 dd), dur=10 (80), note 12 (0c), note 16 (10), end (ff)
        rom[0x1010..0x1016].copy_from_slice(&[0xe3, 0xdd, 0x80, 0x0c, 0x10, 0xff]);

        let disc = discover_flag_psg(&rom).expect("discover flag_psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(disc.tracks[0].is_bgm);
        let wav = render_flag_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
