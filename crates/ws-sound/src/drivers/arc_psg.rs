//! VLQ delta-time 4-channel PSG+PCM sound driver (linear V1 and banked V2).
//!
//! Architecture:
//! - 4 BGM tracks (HW Ch1, Ch3, Ch4 PSG + Ch2 drum track) driven by 1-or-2-byte
//!   variable-length delta times ticked at VBlank (75 Hz, 40,704 CPU cycles).
//! - Variant 1 addresses songs via linear far pointers `(off: u16, seg: u16)`
//!   and uses dual 64-byte left/right pan-volume tables in driver CS.
//! - Variant 2 addresses songs via ROM1 banks `(off: u16, bank: u16)` (`OUT 0xC3`)
//!   and uses a unified 256-byte pan-volume table in driver CS.
//! - 10-byte song header stores four relative `u16` channel offsets (`ch0, ch3,
//!   ch2, ch1`); opcodes cover note-off (`0x80`), velocity note-on (`0x81..=0x9F`),
//!   pan (`0xB1`), volume (`0xB2`), program (`0xC0`), pitch bend (`0xE0`),
//!   single-level repeat loops (`0xFD`/`0xFE`), and track end (`0xFF`).

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, seg_off_to_rom, vblank_max_ticks,
    PsgEventSink, DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Hardware-init signature shared verbatim by V1 and V2:
/// `rep movsw; xor ax, ax; out 0x90, al; mov ax, 0x377; out 0x80..0x86, ax; mov al, 0; out 0x88..0x8e, al; mov al, 0xf; out 0x91, al`.
const INIT_SIG: [u8; 37] = [
    0xf3, 0xa5, 0x33, 0xc0, 0xe6, 0x90, 0xb8, 0x77, 0x03, 0xe7, 0x80, 0xe7, 0x82, 0xe7, 0x84, 0xe7,
    0x86, 0xb0, 0x00, 0xe6, 0x88, 0xe6, 0x89, 0xe6, 0x8a, 0xe6, 0x8b, 0xe6, 0x8d, 0xe6, 0x8c, 0xe6,
    0x8e, 0xb0, 0x0f, 0xe6, 0x91,
];

/// Pitch-table lookup prefix: `sub al, 0x13; xor ah, ah; add ax, ax; mov bx, ax; mov ax, imm16; mov ds, ax`.
const PITCH_PRE: [u8; 9] = [0x2c, 0x13, 0x32, 0xe4, 0x03, 0xc0, 0x8b, 0xd8, 0xb8];

/// BGM table index prefix: `shl bx, 2; add bx, imm16`.
const BGM_TBL_PRE: [u8; 5] = [0xc1, 0xe3, 0x02, 0x81, 0xc3];

const MAX_COMMANDS_PER_TICK: usize = 256;
const MAX_SONGS: usize = 128;
const SILENCE_TAIL_TICKS: u32 = 15;

/// Addressing and pan-table layout variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArcPsgVariant {
    /// Linear `seg:off` song pointers and dual 64-byte right/left pan tables.
    LinearV1 {
        right_pan_off: u16,
        left_pan_off: u16,
    },
    /// Banked ROM1 `(off, bank)` song pointers and unified 256-byte pan-volume table.
    BankedV2 { pan_vol_off: u16 },
}

/// One discovered BGM song in a VLQ delta-time PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcPsgTrack {
    pub index: usize,
    pub file_offset: usize,
    /// Relative offsets for `[ch0, ch3, ch2, ch1]` inside the song block.
    pub ch_offs: [u16; 4],
}

/// Complete discovery result for a VLQ delta-time PSG ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcPsgDiscovery {
    pub drv_base: usize,
    pub wave_file_offset: usize,
    pub pitch_file_offset: usize,
    pub variant: ArcPsgVariant,
    pub tracks: Vec<ArcPsgTrack>,
}

impl ArcPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.tracks
            .iter()
            .enumerate()
            .map(|(idx, t)| DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: t.file_offset,
                first_track: t.index as u16,
                track_count: 3,
                channels: vec![0, 2, 3],
                estimated_seconds: 30.0f32,
                kind: "bgm".to_owned(),
            })
            .collect()
    }
}

fn read_vlq(rom: &[u8], base: usize, pos: &mut u16) -> Option<u16> {
    let b0 = *rom.get(base.saturating_add(usize::from(*pos)))?;
    *pos = pos.wrapping_add(1);
    if b0 < 0x80 {
        Some(u16::from(b0))
    } else {
        let b1 = *rom.get(base.saturating_add(usize::from(*pos)))?;
        *pos = pos.wrapping_add(1);
        Some((u16::from(b0 & 0x7f) << 7) | u16::from(b1))
    }
}

/// True when a channel stream contains no audible note-on (`0x81..=0x9F`) within its first 24 ops.
fn is_channel_silent_stub(rom: &[u8], song_base: usize, start_off: u16) -> bool {
    let mut pos = start_off;
    if read_vlq(rom, song_base, &mut pos).is_none() {
        return true;
    }
    for _ in 0..24 {
        let Some(&op) = rom.get(song_base.saturating_add(usize::from(pos))) else {
            return true;
        };
        pos = pos.wrapping_add(1);
        match op {
            0x81..=0x9f => return false,
            0x80 | 0xfe => {}
            0xb0 | 0xb1 | 0xb2 | 0xc0 | 0xe0 | 0xfd => {
                pos = pos.wrapping_add(1);
            }
            0xff => return true,
            _ => return true,
        }
        if read_vlq(rom, song_base, &mut pos).is_none() {
            return true;
        }
    }
    false
}

/// Attempt to discover a VLQ delta-time PSG+PCM sound driver in `rom`.
pub fn discover_arc_psg(rom: &[u8]) -> Result<ArcPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for VLQ PSG driver".into()));
    }
    let mut search_pos = 0usize;
    while search_pos + INIT_SIG.len() <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_pos..], &INIT_SIG) else {
            break;
        };
        let init_hit = search_pos + rel;
        search_pos = init_hit + 1;

        let drv_base = init_hit & !0xffff;
        let Some(seg) = rom.get(drv_base..drv_base.saturating_add(0x10000).min(rom.len())) else {
            continue;
        };
        let init_rel = init_hit - drv_base;

        // Wave segment loaded just before INIT_SIG: B8 <lo> <hi> 8E D8
        let wave_win_start = init_rel.saturating_sub(24);
        let mut wave_seg = None;
        for p in wave_win_start..init_rel.saturating_sub(4) {
            if seg[p] == 0xb8 && seg.get(p + 3..p + 5) == Some(&[0x8e, 0xd8]) {
                wave_seg = read_u16_le(seg, p + 1);
            }
        }
        let Some(wave_seg) = wave_seg else {
            continue;
        };
        let Some(wave_file_offset) = linear_seg_to_file_offset(rom.len(), wave_seg) else {
            continue;
        };

        // Find BGM table loader (`shl bx, 2; add bx, imm16`) before init_rel.
        let search_start = init_rel.saturating_sub(0x300);
        let mut bgm_tbl_off = None;
        let mut is_v2 = false;
        let mut p = search_start;
        while p + BGM_TBL_PRE.len() + 2 <= init_rel {
            let Some(r) = find_subslice(&seg[p..init_rel], &BGM_TBL_PRE) else {
                break;
            };
            let hit = p + r;
            if let Some(tbl) = read_u16_le(seg, hit + BGM_TBL_PRE.len()) {
                let tail = seg.get(hit + 7..hit + 24).unwrap_or(&[]);
                if find_subslice(tail, &[0x2e, 0x8e, 0x5f, 0x02]).is_some() {
                    bgm_tbl_off = Some(tbl);
                    is_v2 = false;
                    break;
                }
                if find_subslice(tail, &[0x2e, 0x8b, 0x4f, 0x02]).is_some() {
                    bgm_tbl_off = Some(tbl);
                    is_v2 = true;
                    break;
                }
            }
            p = hit + 1;
        }
        let Some(bgm_tbl_off) = bgm_tbl_off else {
            continue;
        };

        // Find pitch table load after init_rel.
        let code_tail = &seg[init_rel..init_rel.saturating_add(0x900).min(seg.len())];
        let Some(pt_rel) = find_subslice(code_tail, &PITCH_PRE) else {
            continue;
        };
        let pt_pos = init_rel + pt_rel;
        let Some(pitch_seg) = read_u16_le(seg, pt_pos + PITCH_PRE.len()) else {
            continue;
        };
        if seg.get(pt_pos + PITCH_PRE.len() + 2..pt_pos + PITCH_PRE.len() + 4)
            != Some(&[0x8e, 0xd8])
        {
            continue;
        }
        let after_ds = pt_pos + PITCH_PRE.len() + 4;
        let pitch_off = if seg.get(after_ds) == Some(&0xbe) {
            read_u16_le(seg, after_ds + 1)
        } else if seg.get(after_ds..after_ds + 2) == Some(&[0x8b, 0x87]) {
            read_u16_le(seg, after_ds + 2)
        } else {
            None
        };
        let Some(pitch_off) = pitch_off else {
            continue;
        };
        let Some(pitch_file_offset) = seg_off_to_rom(rom.len(), pitch_seg, pitch_off) else {
            continue;
        };

        // Extract pan-table offset(s)
        let variant = if is_v2 {
            // V2: `bb <lo> <hi> 03 d8` (mov bx, pan_vol_off; add bx, ax)
            let mut found = None;
            for i in init_rel
                ..init_rel
                    .saturating_add(0x900)
                    .min(seg.len().saturating_sub(5))
            {
                if seg[i] == 0xbb && seg[i + 3] == 0x03 && seg[i + 4] == 0xd8 {
                    found = read_u16_le(seg, i + 1);
                    break;
                }
            }
            let Some(pan_vol_off) = found else {
                continue;
            };
            ArcPsgVariant::BankedV2 { pan_vol_off }
        } else {
            // V1: `2c 40 72 05 b9 <right_lo> <right_hi> eb 05 f6 d8 b9 <left_lo> <left_hi>`
            let pat = [0x2c, 0x40, 0x72, 0x05, 0xb9];
            let Some(pan_rel) = find_subslice(code_tail, &pat) else {
                continue;
            };
            let pan_pos = init_rel + pan_rel;
            let Some(right_pan_off) = read_u16_le(seg, pan_pos + 5) else {
                continue;
            };
            if seg.get(pan_pos + 11) != Some(&0xb9) {
                continue;
            }
            let Some(left_pan_off) = read_u16_le(seg, pan_pos + 12) else {
                continue;
            };
            ArcPsgVariant::LinearV1 {
                right_pan_off,
                left_pan_off,
            }
        };

        // Enumerate BGM table, deduplicating by file_offset.
        let nbanks = rom.len() / 0x10000;
        let mut tracks = Vec::new();
        let mut seen_offsets = Vec::new();
        for idx in 0..MAX_SONGS {
            let ep = drv_base
                .saturating_add(usize::from(bgm_tbl_off))
                .saturating_add(idx * 4);
            let Some(off) = read_u16_le(rom, ep) else {
                break;
            };
            let Some(seg_or_bank) = read_u16_le(rom, ep + 2) else {
                break;
            };
            let file_offset = if is_v2 {
                if seg_or_bank == 0 || seg_or_bank > 0xff || nbanks == 0 {
                    break;
                }
                let bank = (seg_or_bank as usize) % nbanks;
                bank.saturating_mul(0x10000)
                    .saturating_add(usize::from(off))
            } else {
                if !(0x4000..=0xfff0).contains(&seg_or_bank) {
                    break;
                }
                let Some(f) = seg_off_to_rom(rom.len(), seg_or_bank, off) else {
                    break;
                };
                f
            };
            if file_offset.saturating_add(10) > rom.len() {
                break;
            }
            let Some(num_ch) = read_u16_le(rom, file_offset) else {
                break;
            };
            let (Some(c0), Some(c3), Some(c2), Some(c1)) = (
                read_u16_le(rom, file_offset + 2),
                read_u16_le(rom, file_offset + 4),
                read_u16_le(rom, file_offset + 6),
                read_u16_le(rom, file_offset + 8),
            ) else {
                break;
            };
            // Sanity check: header must declare 4 channels with ch0 immediately following the 10-byte header.
            if num_ch != 4 || c0 != 10 || c2 < 10 || c3 < 10 {
                break;
            }
            if seen_offsets.contains(&file_offset) {
                continue;
            }
            let ch_offs = [c0, c3, c2, c1];
            // Check at least one of the 3 PSG channels (ch0, ch3, ch2) has an audible note
            let any_audible = [c0, c3, c2]
                .iter()
                .any(|&co| !is_channel_silent_stub(rom, file_offset, co));
            if !any_audible {
                continue;
            }
            seen_offsets.push(file_offset);
            tracks.push(ArcPsgTrack {
                index: idx,
                file_offset,
                ch_offs,
            });
        }

        if !tracks.is_empty() {
            return Ok(ArcPsgDiscovery {
                drv_base,
                wave_file_offset,
                pitch_file_offset,
                variant,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no VLQ delta-time PSG+PCM driver found".into(),
    ))
}

#[derive(Clone)]
struct TrackCh {
    active: bool,
    hw_ch: u8,
    pos: u16,
    timer: u16,
    pitch: u16,
    bend: i16,
    ch_vol: u8,
    vel: u8,
    cur_vol: u8,
    pan_idx: u8,
    pan_right: bool,
    env_state: u8,
    env_timer: u8,
    loop_ptr: u16,
    loop_cnt: u8,
}

impl TrackCh {
    fn new(hw_ch: u8, rom: &[u8], song_base: usize, start_off: u16, is_v2: bool) -> Self {
        let mut pos = start_off;
        let init_dt = read_vlq(rom, song_base, &mut pos)
            .unwrap_or(0)
            .saturating_add(1);
        Self {
            active: true,
            hw_ch,
            pos,
            timer: init_dt,
            pitch: 0x0377,
            bend: 0,
            ch_vol: if is_v2 { 15 } else { 3 },
            vel: 0,
            cur_vol: 0,
            pan_idx: if is_v2 { 8 } else { 0 },
            pan_right: false,
            env_state: 0,
            env_timer: 0x18,
            loop_ptr: 0,
            loop_cnt: 0,
        }
    }
}

/// Synthesize one discovered track from a VLQ delta-time PSG ROM to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_arc_psg_track_wav(
    rom: &[u8],
    disc: &ArcPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let max_ticks = vblank_max_ticks(max_seconds);
    let is_v2 = matches!(disc.variant, ArcPsgVariant::BankedV2 { .. });

    // Hardware channel order in song header: [ch0, ch3, ch2] (skip ch1 PCM drum track for pure PSG)
    let mut chs = [
        TrackCh::new(0, rom, track.file_offset, track.ch_offs[0], is_v2),
        TrackCh::new(3, rom, track.file_offset, track.ch_offs[1], is_v2),
        TrackCh::new(2, rom, track.file_offset, track.ch_offs[2], is_v2),
    ];

    let mut sink = PsgEventSink::new();
    for hw in 0..4u8 {
        let off = disc.wave_file_offset.saturating_add(usize::from(hw) * 16);
        let wave: [u8; 16] = rom
            .get(off..off.saturating_add(16))
            .and_then(|s| s.try_into().ok())
            .unwrap_or(DEFAULT_SQUARE_WAVE);
        sink.load_wave(0, hw, &wave);
    }
    sink.push_waves(0);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x90, 0x0f);

    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        for st in &mut chs {
            if !st.active {
                continue;
            }
            st.timer = st.timer.saturating_sub(1);
            if st.timer == 0 {
                let mut ops = 0usize;
                while ops < MAX_COMMANDS_PER_TICK && st.active {
                    ops += 1;
                    let Some(&op) = rom.get(track.file_offset.saturating_add(usize::from(st.pos)))
                    else {
                        st.active = false;
                        break;
                    };
                    st.pos = st.pos.wrapping_add(1);
                    let mut fetch_arg = || -> Option<u8> {
                        let b = *rom.get(track.file_offset.saturating_add(usize::from(st.pos)))?;
                        st.pos = st.pos.wrapping_add(1);
                        Some(b)
                    };
                    match op {
                        0x80 => {
                            st.vel = 0;
                            st.env_state = 0xf0;
                        }
                        0x81..=0x9f => {
                            if is_v2 {
                                st.vel = op & 0x0f;
                                st.cur_vol = ((st.ch_vol.saturating_add(st.vel)) >> 2)
                                    .saturating_sub(1)
                                    .min(15);
                            } else {
                                st.vel = (op & 0x0f) >> 1;
                                st.cur_vol = ((st.ch_vol.saturating_add(st.vel)) >> 1)
                                    .saturating_sub(1)
                                    .min(7);
                            }
                            let Some(note) = fetch_arg() else {
                                st.active = false;
                                break;
                            };
                            let idx = usize::from(note.saturating_sub(0x13));
                            if let Some(p) =
                                read_u16_le(rom, disc.pitch_file_offset.saturating_add(idx * 2))
                            {
                                st.pitch = p;
                            }
                            st.env_state = 0x80;
                            st.env_timer = 0x18;
                        }
                        0xb0 | 0xc0 => {
                            if fetch_arg().is_none() {
                                st.active = false;
                                break;
                            }
                        }
                        0xb1 => {
                            let Some(pan) = fetch_arg() else {
                                st.active = false;
                                break;
                            };
                            if is_v2 {
                                st.pan_idx = (pan >> 3) & 0x0f;
                            } else if pan >= 0x40 {
                                st.pan_right = true;
                                st.pan_idx = ((pan - 0x40) >> 4) & 7;
                            } else {
                                st.pan_right = false;
                                st.pan_idx = ((0x40 - pan) >> 4) & 7;
                            }
                        }
                        0xb2 => {
                            let Some(v) = fetch_arg() else {
                                st.active = false;
                                break;
                            };
                            st.ch_vol = v >> 2;
                            if st.vel != 0 {
                                st.cur_vol = if is_v2 {
                                    ((st.ch_vol.saturating_add(st.vel)) >> 2)
                                        .saturating_sub(1)
                                        .min(15)
                                } else {
                                    st.ch_vol.min(7)
                                };
                            }
                        }
                        0xe0 => {
                            let Some(b) = fetch_arg() else {
                                st.active = false;
                                break;
                            };
                            st.bend = (i16::from(b) - 0x40) >> 2;
                        }
                        0xfd => {
                            let Some(cnt) = fetch_arg() else {
                                st.active = false;
                                break;
                            };
                            st.loop_cnt = cnt;
                            st.loop_ptr = st.pos;
                        }
                        0xfe => {
                            st.loop_cnt = st.loop_cnt.wrapping_sub(1);
                            if st.loop_cnt != 0 {
                                st.pos = st.loop_ptr;
                            }
                        }
                        0xff => {
                            st.env_state = 0xff;
                            st.active = false;
                            break;
                        }
                        _ => {
                            st.active = false;
                            break;
                        }
                    }

                    // Post-opcode VLQ delta time (0 = immediately execute next opcode)
                    let Some(dt) = read_vlq(rom, track.file_offset, &mut st.pos) else {
                        st.active = false;
                        break;
                    };
                    if dt != 0 {
                        st.timer = dt;
                        break;
                    }
                }
            }

            // Envelope decay step
            match st.env_state {
                0x80 => {
                    st.env_timer = st.env_timer.saturating_sub(1);
                    if st.env_timer == 0 {
                        st.env_timer = 0x18;
                        st.cur_vol = st.cur_vol.saturating_sub(1);
                        if st.cur_vol <= 1 {
                            st.env_state = 0xfe;
                        }
                    }
                }
                0xf0 => {
                    st.cur_vol = 0;
                    st.env_state = 0;
                }
                _ => {}
            }

            // Hardware output
            if !st.active {
                sink.write_port(cycle, 0x88 + st.hw_ch, 0);
                continue;
            }
            let final_pitch = (i32::from(st.pitch) - i32::from(st.bend)).clamp(0, 0x7ff) as u16;
            sink.write_pitch(cycle, st.hw_ch, final_pitch);

            let vol_byte = match disc.variant {
                ArcPsgVariant::LinearV1 {
                    right_pan_off,
                    left_pan_off,
                } => {
                    let tbl = if st.pan_right {
                        right_pan_off
                    } else {
                        left_pan_off
                    };
                    let idx = usize::from(((st.cur_vol & 7) << 3) | (st.pan_idx & 7));
                    rom.get(
                        disc.drv_base
                            .saturating_add(usize::from(tbl))
                            .saturating_add(idx),
                    )
                    .copied()
                    .unwrap_or(0)
                }
                ArcPsgVariant::BankedV2 { pan_vol_off } => {
                    let idx = usize::from(((st.cur_vol & 0x0f) << 4) | (st.pan_idx & 0x0f));
                    rom.get(
                        disc.drv_base
                            .saturating_add(usize::from(pan_vol_off))
                            .saturating_add(idx),
                    )
                    .copied()
                    .unwrap_or(0)
                }
            };
            sink.write_port(cycle, 0x88 + st.hw_ch, vol_byte);
        }

        if !chs.iter().any(|c| c.active) {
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

    fn build_synthetic_arc_psg_rom() -> Vec<u8> {
        // 1 MiB ROM: drv_base = 0x40000 (seg 0x4000), wave/pitch/song seg = 0x6000 (file 0x60000).
        let mut rom = vec![0u8; 0x100000];
        let drv = 0x40000usize;
        // BGM table loader @ +0x800: shl bx,2; add bx, 0x1000; mov si, cs:[bx]; mov ds, cs:[bx+2]
        let mut c = drv + 0x800;
        rom[c..c + 5].copy_from_slice(&BGM_TBL_PRE);
        c += 5;
        rom[c..c + 2].copy_from_slice(&0x1000u16.to_le_bytes());
        c += 2;
        rom[c..c + 7].copy_from_slice(&[0x2e, 0x8b, 0x37, 0x2e, 0x8e, 0x5f, 0x02]);

        // Wave seg load + INIT_SIG @ +0x900
        let mut i = drv + 0x900;
        rom[i..i + 5].copy_from_slice(&[0xb8, 0x00, 0x60, 0x8e, 0xd8]);
        i += 5;
        rom[i..i + INIT_SIG.len()].copy_from_slice(&INIT_SIG);
        i += INIT_SIG.len();
        // Pitch lookup
        rom[i..i + PITCH_PRE.len()].copy_from_slice(&PITCH_PRE);
        i += PITCH_PRE.len();
        rom[i..i + 8].copy_from_slice(&[0x00, 0x60, 0x8e, 0xd8, 0xbe, 0x40, 0x00, 0x8b]);
        i += 8;
        // Pan tables V1: right @ 0x0f00, left @ 0x0f40
        rom[i..i + 14].copy_from_slice(&[
            0x2c, 0x40, 0x72, 0x05, 0xb9, 0x00, 0x0f, 0xeb, 0x05, 0xf6, 0xd8, 0xb9, 0x40, 0x0f,
        ]);

        // Populate pan tables (vol 0..7 -> 0x00..0xee)
        for v in 0..8usize {
            let b = ((v as u8 * 2) << 4) | (v as u8 * 2);
            rom[drv + 0x0f00 + v * 8..drv + 0x0f00 + (v + 1) * 8].fill(b);
            rom[drv + 0x0f40 + v * 8..drv + 0x0f40 + (v + 1) * 8].fill(b);
        }
        // BGM table @ 0x1000: song 0 at 0x6000:0x0200, phantom garbage entry 1 at 0x6000:0x0300.
        rom[drv + 0x1000..drv + 0x1004].copy_from_slice(&[0x00, 0x02, 0x00, 0x60]);
        rom[drv + 0x1004..drv + 0x1008].copy_from_slice(&[0x00, 0x03, 0x00, 0x60]);

        // Wave & pitch table at 0x6000:0x0000 (file 0x60000)
        for ch in 0..4 {
            rom[0x60000 + ch * 16..0x60000 + (ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
        // Note 0x30 -> idx = 0x30 - 0x13 = 0x1d
        rom[0x60040 + 0x1d * 2..0x60040 + 0x1e * 2].copy_from_slice(&0x0600u16.to_le_bytes());

        // Song 0 at 0x6000:0x0200 (file 0x60200): num_ch=4, c0=10
        let s = 0x60200usize;
        rom[s..s + 10].copy_from_slice(&[4, 0, 10, 0, 20, 0, 20, 0, 20, 0]);
        // ch0 @ +10: init_dt=0, 0xb2 0x1c (vol=7), dt=0, 0x9f 0x30 (note on), dt=30, 0xff
        rom[s + 10..s + 19].copy_from_slice(&[0x00, 0xb2, 0x1c, 0x00, 0x9f, 0x30, 30, 0xff, 0x00]);
        // ch2/ch3 @ +20: immediate stop
        rom[s + 20..s + 22].copy_from_slice(&[0x00, 0xff]);
        // Phantom entry 1 at 0x6000:0x0300: invalid num_ch and c0 != 10 (must be rejected)
        let g = 0x60300usize;
        rom[g..g + 10]
            .copy_from_slice(&[0xd2, 0x94, 0x16, 0xa7, 0x20, 0x00, 0x20, 0x00, 0x20, 0x00]);
        rom
    }

    #[test]
    fn arc_psg_discovers_and_renders_audible_wav() {
        let rom = build_synthetic_arc_psg_rom();
        let disc = discover_arc_psg(&rom).expect("should discover arc_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_arc_psg_track_wav(&rom, &disc, 0, 1.0).expect("should render wav");
        assert_eq!(&wav[..4], b"RIFF");
        let (samples, _) = wav[44..].as_chunks::<2>();
        let peak = samples
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
