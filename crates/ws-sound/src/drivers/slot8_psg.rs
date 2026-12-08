//! 8-slot envelope PSG sound driver (4 BGM + 4 SFX slots, VBlank ticked).
//!
//! Architecture:
//! - 8 virtual slots (`0..=3` BGM, `4..=7` SFX) mapped onto WonderSwan PSG
//!   channels 1-4 (`ch = slot & 3`), with SFX slots overriding BGM slots on the
//!   same hardware channel and restoring the BGM slot on completion.
//! - Data segment (`DS`, linear ROM segment `0x4000..=0xFFFF`) layout:
//!   - `0x0000..=0x003F`: 64-byte duration table (indexed by `(op & 0x3F) + dur_bank`).
//!   - `0x0040..=0x00EF`: 16-byte packed 4-bit waveforms.
//!   - `0x00F0..`: `u16` envelope-table pointers (each envelope is a sequence of
//!     `(ticks: u8, vol_lr: u8)` pairs; `ticks == 0` holds the current volume).
//!   - `song_tbl` (typically `0x0250`): `u16` pointers to song headers. Each song
//!     header is a sequence of `(slot: u8, stream_off: u16)` records terminated by
//!     a byte with bit 7 set (`>= 0x80`).
//! - Stream byte encoding:
//!   - `0x00..=0x47`: note (clamped to `0..=64` after signed transpose, looked up in
//!     a 65-entry `u16` pitch table in CS + detune).
//!   - `0x48`: rest (silences channel for current duration).
//!   - `0x49`: tie (extends previous note for current duration without retrigger).
//!   - `0x60..=0x7F`: Ch4 LFSR noise control (bit 3 clear enables noise `(op & 7) | 0x18`;
//!     bit 3 set disables noise).
//!   - `0x80..=0xBF`: set current note duration from `dur_tbl[(op & 0x3F) + dur_bank]`.
//!   - `0xC0..=0xFE`: 16-way control dispatch on `op & 0x0F`:
//!     - `0`: select envelope `arg`
//!     - `1`: select waveform `arg` (mutes channel briefly before copy)
//!     - `2`: set per-nibble volume attenuation `arg`
//!     - `3`: set signed transpose `arg`
//!     - `4`: loop start (`count = arg`, saves loop target)
//!     - `5`: loop end (decrements `count`, branches back if nonzero)
//!     - `6`: call subroutine `u16`
//!     - `7`: return from subroutine
//!     - `8`: unconditional jump `u16`
//!     - `9`: set pitch detune `u8` (zero-extended)
//!     - `A`: set tie/legato flag
//!     - `B`: clear tie/legato flag
//!     - `C`: set duration table bank offset `arg`
//!     - `D`/`E`: no-op
//!     - `F`: end of stream
//!   - `0xFF`: end of stream.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Tick prologue signature: `pusha; push ds; mov ax, <seg16>; mov ds, ax; mov bp, <ram16>`.
const TICK_PREFIX_A: [u8; 3] = [0x60, 0x1e, 0xb8];
/// Second part of tick prologue after `<seg16>`: `mov ds, ax; mov bp, ...` followed by
/// `mov al, [bp+0x100]; mov [bp+0x101], al`.
const TICK_MID_SIG: [u8; 3] = [0x8e, 0xd8, 0xbd];
const TICK_TAIL_SIG: [u8; 8] = [0x8a, 0x86, 0x00, 0x01, 0x88, 0x86, 0x01, 0x01];

/// Pitch lookup signature in stream interpreter:
/// `add dx, ax; mov ax, cs:[si + pitch_tbl]`.
const PITCH_REF_SIG: [u8; 5] = [0x03, 0xd0, 0x2e, 0x8b, 0x84];

/// Maximum non-blocking opcodes per slot per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum song table entries scanned.
const MAX_SONGS: usize = 128;
/// Silence tail in VBlank ticks after all slots finish.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX track in an 8-slot envelope PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot8Track {
    pub index: usize,
    pub is_sfx: bool,
    pub header_offset: usize,
    /// `(slot 0..7, stream_offset_within_ds)`.
    pub slots: Vec<(u8, u16)>,
}

/// Complete discovery result for an 8-slot envelope PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot8PsgDiscovery {
    pub segment_file_offset: usize,
    pub data_segment: u16,
    pub code_seg_file_offset: usize,
    pub pitch_tbl_cs: u16,
    pub song_tbl_ds: u16,
    pub wave_tbl_ds: u16,
    pub env_tbl_ds: u16,
    pub tracks: Vec<Slot8Track>,
}

impl Slot8PsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let mut chs: Vec<u8> = t.slots.iter().map(|&(s, _)| s & 3).collect();
            chs.sort_unstable();
            chs.dedup();
            let (kind, name, estimated_seconds) = if t.is_sfx {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
            } else {
                bgm_num += 1;
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
            };
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: t.header_offset,
                first_track: t.index as u16,
                track_count: chs.len().max(1) as u16,
                channels: chs,
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

/// True when a stream immediately ends (`0xFF`/`0xCF`) before any note or noise command.
fn is_immediate_stop_stream(ds: &[u8], start_off: u16) -> bool {
    let mut pos = usize::from(start_off);
    for _ in 0..16 {
        let Some(&op) = ds.get(pos) else {
            return true;
        };
        if op == 0xff {
            return true;
        }
        if op < 0x48 || (0x60..0x80).contains(&op) {
            return false;
        }
        if op == 0x48 || op == 0x49 || (0x80..0xc0).contains(&op) {
            pos = pos.saturating_add(1);
            continue;
        }
        if op >= 0xc0 {
            match op & 0x0f {
                0x0f => return true,
                0x00..=0x04 | 0x09 | 0x0c => pos = pos.saturating_add(2),
                0x06 | 0x08 => return false,
                _ => pos = pos.saturating_add(1),
            }
        } else {
            pos = pos.saturating_add(1);
        }
    }
    false
}

/// Discover an 8-slot envelope PSG sound driver in `rom`.
pub fn discover_slot8_psg(rom: &[u8]) -> Option<Slot8PsgDiscovery> {
    if rom.len() < 0x10000 {
        return None;
    }

    let mut search = 0usize;
    while let Some(rel) = find_subslice(&rom[search..], &TICK_PREFIX_A) {
        let pos = search + rel;
        search = pos + 1;

        if pos + 18 > rom.len() {
            break;
        }
        if rom[pos + 5..pos + 8] != TICK_MID_SIG || rom[pos + 10..pos + 18] != TICK_TAIL_SIG {
            continue;
        }

        let Some(data_segment) = read_u16_le(rom, pos + 3) else {
            continue;
        };
        let Some(ds_file_off) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let ds_end = ds_file_off.saturating_add(0x10000).min(rom.len());
        let ds = &rom[ds_file_off..ds_end];
        if ds.len() < 0x300 {
            continue;
        }

        // Locate pitch table reference within +0x180..+0x380 of tick prologue.
        let win_start = pos.saturating_add(0x180);
        let win_end = pos.saturating_add(0x380).min(rom.len());
        if win_start >= win_end {
            continue;
        }
        let Some(p_rel) = find_subslice(&rom[win_start..win_end], &PITCH_REF_SIG) else {
            continue;
        };
        let Some(pitch_tbl_cs) = read_u16_le(rom, win_start + p_rel + PITCH_REF_SIG.len()) else {
            continue;
        };

        // Infer CS base from pos (aligned to 0x10000 in top linear window).
        let code_seg_file_offset = pos & !0xffff;
        let cs_end = code_seg_file_offset.saturating_add(0x10000).min(rom.len());
        let cs = &rom[code_seg_file_offset..cs_end];

        // Validate pitch table (65 monotonically increasing 11-bit periods).
        let pitch_off = usize::from(pitch_tbl_cs);
        if pitch_off + 65 * 2 > cs.len() {
            continue;
        }
        let Some(p0) = read_u16_le(cs, pitch_off) else {
            continue;
        };
        let Some(p64) = read_u16_le(cs, pitch_off + 64 * 2) else {
            continue;
        };
        if p0 >= p64 || p64 > 0x07ff {
            continue;
        }

        // Extract song table offset from `mov bx, <song_tbl>` near tick+0x90..+0xb0.
        let mut song_tbl_ds = 0x0250u16;
        let s_win_start = pos.saturating_add(0x88);
        let s_win_end = pos.saturating_add(0xb8).min(rom.len());
        if s_win_start + 5 <= s_win_end {
            if let Some(sb) = find_subslice(&rom[s_win_start..s_win_end], &[0x8b, 0xf0, 0xbb]) {
                if let Some(v) = read_u16_le(rom, s_win_start + sb + 3) {
                    song_tbl_ds = v;
                }
            }
        }

        let wave_tbl_ds = 0x0040u16;
        let env_tbl_ds = 0x00f0u16;

        // Determine song table bound: lowest non-zero valid header pointer > song_tbl_ds.
        let tbl_off = usize::from(song_tbl_ds);
        let mut min_hdr = ds.len();
        let mut raw_ptrs = Vec::new();
        for i in 0..MAX_SONGS {
            let p_off = tbl_off.saturating_add(i * 2);
            if p_off + 2 > min_hdr || p_off + 2 > ds.len() {
                break;
            }
            let hdr = read_u16_le(ds, p_off)?;
            let hdr_usize = usize::from(hdr);
            if hdr_usize <= tbl_off || hdr_usize >= ds.len() {
                break;
            }
            if hdr_usize < min_hdr {
                min_hdr = hdr_usize;
            }
            raw_ptrs.push((i, hdr));
        }

        let mut tracks = Vec::new();
        for (i, hdr) in raw_ptrs {
            let mut hpos = usize::from(hdr);
            let mut slots = Vec::new();
            let mut valid = true;
            while hpos < ds.len() {
                let slot = ds[hpos];
                if (slot & 0x80) != 0 {
                    break;
                }
                if slot >= 8 || hpos + 3 > ds.len() || slots.len() >= 8 {
                    valid = false;
                    break;
                }
                let sptr = read_u16_le(ds, hpos + 1)?;
                if usize::from(sptr) >= ds.len() {
                    valid = false;
                    break;
                }
                slots.push((slot, sptr));
                hpos += 3;
            }
            if !valid || slots.is_empty() {
                continue;
            }
            // Filter out immediate-stop / mute stubs.
            if slots
                .iter()
                .all(|&(_, sptr)| is_immediate_stop_stream(ds, sptr))
            {
                continue;
            }
            let is_sfx = slots.iter().any(|&(s, _)| s >= 4);
            tracks.push(Slot8Track {
                index: i,
                is_sfx,
                header_offset: ds_file_off.saturating_add(usize::from(hdr)),
                slots,
            });
        }

        if tracks.is_empty() {
            continue;
        }

        return Some(Slot8PsgDiscovery {
            segment_file_offset: ds_file_off,
            data_segment,
            code_seg_file_offset,
            pitch_tbl_cs,
            song_tbl_ds,
            wave_tbl_ds,
            env_tbl_ds,
            tracks,
        });
    }

    None
}

#[derive(Default, Clone)]
struct SlotState {
    active: bool,
    muted_by_sfx: bool,
    pc: u16,
    loop_pc: u16,
    ret_pc: u16,
    pitch: u16,
    detune: u16,
    env_ptr: u16,
    env_start: u16,
    flags: u8,
    ticks_left: u8,
    duration: u8,
    wave_idx: u8,
    transpose: i8,
    loop_count: u8,
    dur_bank: u8,
    env_ticks: u8,
    vol_lr: u8,
    ctrl_bits: u8,
    atten_lr: u8,
}

#[inline]
fn apply_atten(vol_lr: u8, atten_lr: u8) -> u8 {
    let lo = (vol_lr & 0x0f).saturating_sub(atten_lr & 0x0f);
    let hi = (vol_lr >> 4).saturating_sub(atten_lr >> 4);
    (hi << 4) | lo
}

fn load_slot_wave(
    ds: &[u8],
    wave_tbl_ds: u16,
    wave_idx: u8,
    hw_ch: u8,
    cycle: u64,
    sink: &mut PsgEventSink,
) {
    let off = usize::from(wave_tbl_ds).saturating_add(usize::from(wave_idx) * 16);
    if let Some(slice) = ds.get(off..off + 16) {
        let mut wave = [0u8; 16];
        wave.copy_from_slice(slice);
        sink.load_wave(cycle, hw_ch, &wave);
    }
}

/// Synthesize a discovered 8-slot envelope PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_slot8_psg_track_wav(
    rom: &[u8],
    disc: &Slot8PsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let ds = rom
        .get(
            disc.segment_file_offset
                ..disc
                    .segment_file_offset
                    .saturating_add(0x10000)
                    .min(rom.len()),
        )
        .ok_or_else(|| Error::Malformed("slot8-psg data segment out of bounds".into()))?;
    let cs = rom
        .get(
            disc.code_seg_file_offset
                ..disc
                    .code_seg_file_offset
                    .saturating_add(0x10000)
                    .min(rom.len()),
        )
        .ok_or_else(|| Error::Malformed("slot8-psg code segment out of bounds".into()))?;

    let mut slots: [SlotState; 8] = core::array::from_fn(|_| SlotState::default());
    for &(slot_id, sptr) in &track.slots {
        let s = usize::from(slot_id & 7);
        slots[s] = SlotState {
            active: true,
            pc: sptr.wrapping_sub(1),
            flags: 1,
            ticks_left: 1,
            duration: 1,
            ctrl_bits: 1u8 << (s & 3),
            ..SlotState::default()
        };
    }
    // If both BGM slot c and SFX slot c+4 are active, mute BGM slot c until SFX finishes.
    for c in 0..4 {
        if slots[c].active && slots[c + 4].active {
            slots[c].muted_by_sfx = true;
        }
    }

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x00);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x88, 0x00);
    sink.write_port(0, 0x89, 0x00);
    sink.write_port(0, 0x8a, 0x00);
    sink.write_port(0, 0x8b, 0x00);
    sink.push_waves(0);

    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        for slot_idx in 0..8usize {
            if !slots[slot_idx].active {
                continue;
            }
            let hw_ch = (slot_idx & 3) as u8;
            let ch_bit = 1u8 << hw_ch;

            slots[slot_idx].ticks_left = slots[slot_idx].ticks_left.wrapping_sub(1);
            if slots[slot_idx].ticks_left != 0 {
                // Step volume envelope if active.
                if slots[slot_idx].env_ticks != 0 {
                    slots[slot_idx].env_ticks = slots[slot_idx].env_ticks.wrapping_sub(1);
                    if slots[slot_idx].env_ticks == 0 {
                        let ep = usize::from(slots[slot_idx].env_ptr);
                        if let (Some(&next_ticks), Some(&raw_vol)) =
                            (ds.get(ep.wrapping_add(1)), ds.get(ep.wrapping_add(2)))
                        {
                            slots[slot_idx].env_ticks = next_ticks;
                            slots[slot_idx].env_ptr = slots[slot_idx].env_ptr.wrapping_add(2);
                            let vol = apply_atten(raw_vol, slots[slot_idx].atten_lr);
                            slots[slot_idx].vol_lr = vol;
                            if !slots[slot_idx].muted_by_sfx {
                                sink.write_port(cycle, 0x88 + hw_ch, vol);
                            }
                        }
                    }
                }
                continue;
            }

            // Fetch and execute stream commands until a note/rest/tie or end.
            let mut cmds = 0usize;
            while cmds < MAX_COMMANDS_PER_TICK && slots[slot_idx].active {
                cmds += 1;
                slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                let Some(&op) = ds.get(usize::from(slots[slot_idx].pc)) else {
                    slots[slot_idx].active = false;
                    break;
                };

                if op < 0x60 {
                    if op == 0x48 {
                        // Rest
                        slots[slot_idx].ticks_left = slots[slot_idx].duration;
                        slots[slot_idx].env_ticks = 0;
                        slots[slot_idx].vol_lr = 0;
                        if !slots[slot_idx].muted_by_sfx {
                            sink.write_port(cycle, 0x88 + hw_ch, 0);
                        }
                        break;
                    }
                    // Note or tie (0x49)
                    slots[slot_idx].flags &= !0x04;
                    if op == 0x49 {
                        slots[slot_idx].flags |= 0x04;
                    } else {
                        let transposed = (op as i8).wrapping_add(slots[slot_idx].transpose);
                        let note_idx = if transposed < 0 {
                            0usize
                        } else {
                            usize::from(transposed as u8).min(64)
                        };
                        let p_off = usize::from(disc.pitch_tbl_cs).saturating_add(note_idx * 2);
                        let base_pitch = read_u16_le(cs, p_off).unwrap_or(0);
                        let pitch = base_pitch.wrapping_add(slots[slot_idx].detune) & 0x07ff;
                        slots[slot_idx].pitch = pitch;
                        if !slots[slot_idx].muted_by_sfx {
                            sink.write_pitch(cycle, hw_ch, pitch);
                        }
                    }
                    slots[slot_idx].ticks_left = slots[slot_idx].duration;
                    if (slots[slot_idx].flags & 0x0c) == 0 {
                        // Trigger envelope
                        let es = usize::from(slots[slot_idx].env_start);
                        let (et, raw_vol) = (
                            ds.get(es).copied().unwrap_or(0),
                            ds.get(es.wrapping_add(1)).copied().unwrap_or(0xff),
                        );
                        slots[slot_idx].env_ticks = et;
                        slots[slot_idx].env_ptr = slots[slot_idx].env_start.wrapping_add(1);
                        let vol = apply_atten(raw_vol, slots[slot_idx].atten_lr);
                        slots[slot_idx].vol_lr = vol;
                        if !slots[slot_idx].muted_by_sfx {
                            sink.write_port(cycle, 0x88 + hw_ch, vol);
                            let cb = slots[slot_idx].ctrl_bits;
                            let clear_mask = !((cb << 4) | cb);
                            let next_ctrl = (sink.snd_ctrl & clear_mask) | cb;
                            sink.write_port(cycle, 0x90, next_ctrl);
                        }
                    }
                    break;
                } else if op < 0x80 {
                    // Noise control (0x60..=0x7F)
                    if (op & 0x08) == 0 {
                        let noise_val = (op & 0x07) | 0x18;
                        slots[slot_idx].pitch = u16::from(noise_val);
                        slots[slot_idx].flags |= 0x02;
                        slots[slot_idx].ctrl_bits |= 0x88;
                        if !slots[slot_idx].muted_by_sfx {
                            sink.write_port(cycle, 0x8e, noise_val);
                        }
                    } else {
                        slots[slot_idx].flags &= !0x02;
                        slots[slot_idx].ctrl_bits &= 0x7f;
                        if !slots[slot_idx].muted_by_sfx {
                            sink.write_port(cycle, 0x8e, 0);
                            sink.write_port(cycle, 0x90, sink.snd_ctrl & 0x7f);
                        }
                    }
                } else if op < 0xc0 {
                    // Duration lookup
                    let idx = usize::from((op & 0x3f).wrapping_add(slots[slot_idx].dur_bank));
                    slots[slot_idx].duration = ds.get(idx).copied().unwrap_or(1).max(1);
                } else if op == 0xff || (op & 0x0f) == 0x0f {
                    // End of stream
                    if !slots[slot_idx].muted_by_sfx {
                        sink.write_port(cycle, 0x88 + hw_ch, 0);
                        let next_ctrl = sink.snd_ctrl & !(ch_bit | (ch_bit << 4));
                        sink.write_port(cycle, 0x90, next_ctrl);
                    }
                    slots[slot_idx].active = false;
                    // If an SFX slot finished, restore underlying BGM slot on same hw channel.
                    if slot_idx >= 4 {
                        let bgm_idx = slot_idx & 3;
                        slots[bgm_idx].muted_by_sfx = false;
                        if slots[bgm_idx].active {
                            load_slot_wave(
                                ds,
                                disc.wave_tbl_ds,
                                slots[bgm_idx].wave_idx,
                                hw_ch,
                                cycle,
                                &mut sink,
                            );
                            sink.write_port(cycle, 0x88 + hw_ch, slots[bgm_idx].vol_lr);
                            sink.write_pitch(cycle, hw_ch, slots[bgm_idx].pitch);
                            sink.write_port(cycle, 0x90, sink.snd_ctrl | slots[bgm_idx].ctrl_bits);
                        }
                    }
                    break;
                } else {
                    match op & 0x0f {
                        0x00 => {
                            // Select envelope
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                let e_off = usize::from(disc.env_tbl_ds)
                                    .saturating_add(usize::from(arg) * 2);
                                if let Some(ptr) = read_u16_le(ds, e_off) {
                                    slots[slot_idx].env_start = ptr;
                                }
                            }
                        }
                        0x01 => {
                            // Select waveform
                            if !slots[slot_idx].muted_by_sfx {
                                sink.write_port(cycle, 0x88 + hw_ch, 0);
                            }
                            slots[slot_idx].ctrl_bits |= ch_bit;
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].wave_idx = arg;
                                if !slots[slot_idx].muted_by_sfx {
                                    load_slot_wave(
                                        ds,
                                        disc.wave_tbl_ds,
                                        arg,
                                        hw_ch,
                                        cycle,
                                        &mut sink,
                                    );
                                }
                            }
                        }
                        0x02 => {
                            // Set attenuation
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].atten_lr = arg;
                            }
                        }
                        0x03 => {
                            // Set transpose
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].transpose = arg as i8;
                            }
                        }
                        0x04 => {
                            // Loop start
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].loop_count = arg;
                                slots[slot_idx].loop_pc = slots[slot_idx].pc;
                            }
                        }
                        0x05 => {
                            // Loop end
                            slots[slot_idx].loop_count = slots[slot_idx].loop_count.wrapping_sub(1);
                            if slots[slot_idx].loop_count != 0 {
                                slots[slot_idx].pc = slots[slot_idx].loop_pc;
                            }
                        }
                        0x06 => {
                            // Subroutine call
                            let p = usize::from(slots[slot_idx].pc.wrapping_add(1));
                            if let Some(target) = read_u16_le(ds, p) {
                                slots[slot_idx].ret_pc = slots[slot_idx].pc.wrapping_add(2);
                                slots[slot_idx].pc = target.wrapping_sub(1);
                            }
                        }
                        0x07 => {
                            // Subroutine return
                            slots[slot_idx].pc = slots[slot_idx].ret_pc;
                        }
                        0x08 => {
                            // Unconditional jump
                            let p = usize::from(slots[slot_idx].pc.wrapping_add(1));
                            if let Some(target) = read_u16_le(ds, p) {
                                slots[slot_idx].pc = target.wrapping_sub(1);
                            }
                        }
                        0x09 => {
                            // Pitch detune
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].detune = u16::from(arg);
                            }
                        }
                        0x0a => slots[slot_idx].flags |= 0x08,
                        0x0b => slots[slot_idx].flags &= !0x08,
                        0x0c => {
                            slots[slot_idx].pc = slots[slot_idx].pc.wrapping_add(1);
                            if let Some(&arg) = ds.get(usize::from(slots[slot_idx].pc)) {
                                slots[slot_idx].dur_bank = arg;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if slots.iter().any(|s| s.active) {
            idle_ticks = 0;
        } else {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        }
    }

    let total_cycles = (simulated_ticks as u64)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("slot8-psg cycle count overflow".into()))?;
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::common::DEFAULT_SQUARE_WAVE;

    fn build_synthetic_rom() -> Vec<u8> {
        // 128 KB ROM: segment 0xE000 at 0x00000 (code), segment 0xF000 at 0x10000 (data).
        let mut rom = vec![0u8; 0x20000];
        let code = 0x00000usize;
        let data = 0x10000usize;

        // Place tick prologue at code+0x0200 pointing to DS=0xF000.
        let t = code + 0x0200;
        rom[t..t + 3].copy_from_slice(&TICK_PREFIX_A);
        rom[t + 3..t + 5].copy_from_slice(&0xf000u16.to_le_bytes());
        rom[t + 5..t + 8].copy_from_slice(&TICK_MID_SIG);
        rom[t + 8..t + 10].copy_from_slice(&0x3ac0u16.to_le_bytes());
        rom[t + 10..t + 18].copy_from_slice(&TICK_TAIL_SIG);

        // Song table reference at t+0x96: mov si, ax; mov bx, 0x0250
        rom[t + 0x96..t + 0x99].copy_from_slice(&[0x8b, 0xf0, 0xbb]);
        rom[t + 0x99..t + 0x9b].copy_from_slice(&0x0250u16.to_le_bytes());

        // Pitch table reference at t+0x200 -> pitch table at cs:0x0700.
        rom[t + 0x200..t + 0x205].copy_from_slice(&PITCH_REF_SIG);
        rom[t + 0x205..t + 0x207].copy_from_slice(&0x0700u16.to_le_bytes());
        for i in 0..65u16 {
            let p = 0x0100 + i * 0x18;
            rom[code + 0x0700 + usize::from(i) * 2..code + 0x0700 + usize::from(i) * 2 + 2]
                .copy_from_slice(&p.to_le_bytes());
        }

        // Data segment: duration table at 0x0000, wave 0 at 0x0040, env 0 at 0x00f0 -> 0x0110.
        rom[data + 4] = 8;
        rom[data + 0x0040..data + 0x0050].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        rom[data + 0x00f0..data + 0x00f2].copy_from_slice(&0x0110u16.to_le_bytes());
        rom[data + 0x0110..data + 0x0114].copy_from_slice(&[0x00, 0xee, 0x00, 0x00]);

        // Song table at 0x0250: song 0 -> header at 0x0260, song 1 -> mute stub at 0x0254 (0xFF).
        rom[data + 0x0250..data + 0x0252].copy_from_slice(&0x0260u16.to_le_bytes());
        rom[data + 0x0252..data + 0x0254].copy_from_slice(&0x0254u16.to_le_bytes());
        rom[data + 0x0254] = 0xff;

        // Song 0 header at 0x0260: slot 0 -> stream 0x0270, end 0xFF.
        rom[data + 0x0260] = 0x00;
        rom[data + 0x0261..data + 0x0263].copy_from_slice(&0x0270u16.to_le_bytes());
        rom[data + 0x0263] = 0xff;

        // Stream at 0x0270: env 0, wave 0, dur 4 (8 ticks), notes 0x20, 0x24, 0x27, end.
        let stream = [0xf0, 0x00, 0xf1, 0x00, 0x84, 0x20, 0x24, 0x27, 0xff];
        rom[data + 0x0270..data + 0x0270 + stream.len()].copy_from_slice(&stream);
        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_slot8_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_slot8_psg(&rom).expect("should discover slot8-psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(!disc.tracks[0].is_sfx);

        let wav = render_slot8_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
