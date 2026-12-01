//! Far-pointer envelope PSG sound driver discovery and bounded preview synthesis.
//!
//! Architecture:
//! - 3-channel BGM (WonderSwan channels 1-3) + 1-channel SFX (channel 4, with
//!   optional LFSR noise) driven by an HBlank timer at 12,000 Hz.
//! - Shared 64 KiB data segment holding 16-byte volume envelopes, 16-byte 4-bit
//!   wavetables, 16-byte signed pitch-LFO tables, a 4-byte far-pointer SFX
//!   table, and a 4-byte far-pointer BGM table.
//! - Each BGM entry points to a 6-byte header of three relative `u16` channel
//!   stream offsets (`0x0000` = channel inactive). Each SFX entry points
//!   directly to a channel-4 sequence stream.

use crate::hardware::OUTPUT_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack, MAX_RENDER_SECONDS, PREVIEW_MAX_EVENTS};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};
use ws_rom::{BankState, RomGeometry};

/// 12-TET 11-bit period table prefix (first 8 entries = 16 bytes).
const PITCH_TABLE_PREFIX: [u8; 16] = [
    0x23, 0x01, 0x7e, 0x01, 0xd0, 0x01, 0x31, 0x02, 0x88, 0x02, 0xd4, 0x02, 0x29, 0x03, 0x65, 0x03,
];

/// HBlank tempo-divisor instruction sequence:
/// `shr ax, 1; add ax, 15000; xor dx, dx; div bx`.
const TEMPO_DIVISOR_SIG: [u8; 9] = [0xd1, 0xe8, 0x05, 0x98, 0x3a, 0x33, 0xd2, 0xf7, 0xf3];

/// Number of 16-bit entries in the driver's pitch table.
const PITCH_TABLE_LEN: usize = 88;
/// Byte offset from the pitch table to the BGM table registration routine.
const SET_BGM_TABLE_REL: u16 = 0x00ca;
/// Byte offset from the pitch table to the channel-4 SFX trigger routine.
const PLAY_SFX_REL: u16 = 0x03e6;
/// Maximum distance from pitch table to tempo-divisor signature.
const MAX_TEMPO_SIG_DISTANCE: usize = 0x600;
/// Maximum tracks accepted per table during discovery.
const MAX_TABLE_ENTRIES: usize = 128;
/// Maximum sequence bytes validated per channel during discovery.
const MAX_VALIDATE_BYTES: usize = 4096;
/// Maximum non-blocking commands executed per sequencer tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// WonderSwan scanline length in CPU cycles (12,000 HBlanks/sec at 3.072 MHz).
const CYCLES_PER_HBLANK: u64 = 256;
/// Fixed HBlank reload for SFX sequencer and pitch LFO ticks (~62.18 Hz).
const LFO_SFX_RELOAD: u16 = 0x00c0;
/// Default BPM initialized by driver reset (`0x78` = 120 BPM).
const DEFAULT_BPM: u8 = 0x78;
/// Silence tail (in HBlanks, ~0.2 s) appended after all channels stop.
const SILENCE_TAIL_HBLANKS: u64 = 2_400;

/// One discovered BGM or SFX entry in a far-pointer PSG data segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FarPsgTrack {
    pub is_sfx: bool,
    /// Offset of the song header (BGM) or sequence stream (SFX) within `data_segment`.
    pub entry_offset: u16,
    /// Up to 3 active channel stream offsets (BGM) or `[entry_offset, 0, 0]` (SFX).
    pub channel_offsets: [Option<u16>; 3],
    /// Whether any channel in this track contains an explicit loop marker (`0xFE`).
    pub has_loop: bool,
}

/// Complete discovery result for a far-pointer envelope PSG sound bank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FarPsgDiscovery {
    pub data_segment: u16,
    pub segment_file_offset: usize,
    pub pitch_table: [u16; PITCH_TABLE_LEN],
    pub tracks: Vec<FarPsgTrack>,
}

impl FarPsgDiscovery {
    /// Convert discovered tracks into the shared `preview::DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let (kind, name, channels, estimated_seconds) = if t.is_sfx {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), vec![3], 2.0f32)
            } else {
                bgm_num += 1;
                let chs: Vec<u8> = t
                    .channel_offsets
                    .iter()
                    .enumerate()
                    .filter_map(|(c, opt)| opt.map(|_| c as u8))
                    .collect();
                let est = if t.has_loop { 30.0f32 } else { 10.0f32 };
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), chs, est)
            };
            let track_count = channels.len().max(1) as u16;
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: self
                    .segment_file_offset
                    .saturating_add(usize::from(t.entry_offset)),
                first_track: idx as u16,
                track_count,
                channels,
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let b0 = *buf.get(off)?;
    let b1 = *buf.get(off.checked_add(1)?)?;
    Some(u16::from_le_bytes([b0, b1]))
}

/// Validate a single channel sequence stream and report `(valid, has_loop)`.
fn validate_sequence(seg: &[u8], start: u16) -> (bool, bool) {
    let mut pos = usize::from(start);
    let end_limit = pos.saturating_add(MAX_VALIDATE_BYTES).min(seg.len());
    let mut has_loop = false;
    let mut has_note = false;
    while pos < end_limit {
        let op = seg[pos];
        pos += 1;
        match op {
            0x00..=0x5f => {
                if pos.saturating_add(2) > seg.len() {
                    return (false, false);
                }
                pos += 2;
                has_note = true;
            }
            0x60..=0xbf => {
                has_note = true;
            }
            0xc0..=0xdf => {}
            0xe0 | 0xe4 | 0xf2 => {
                if pos.saturating_add(2) > seg.len() {
                    return (false, false);
                }
                let ptr = usize::from(u16::from_le_bytes([seg[pos], seg[pos + 1]]));
                if ptr.saturating_add(16) > seg.len() {
                    return (false, false);
                }
                pos += 2;
            }
            0xf0 | 0xf1 | 0xf4 | 0xf5 | 0xfb => {
                if pos >= seg.len() {
                    return (false, false);
                }
                pos += 1;
            }
            0xf8..=0xfa => {}
            0xfe => {
                has_loop = true;
            }
            0xff => {
                return (has_note, has_loop);
            }
            _ => {
                // Unrecognized control opcode: reject during structural validation.
                return (false, false);
            }
        }
    }
    (false, false)
}

/// Find `mov ax, imm16; mov bx, imm16; call driver_seg:set_bgm_table_off`.
fn find_bgm_table_call(rom: &[u8], driver_seg: u16, set_bgm_off: u16) -> Option<(u16, u16)> {
    let call_bytes = [
        0x9a,
        set_bgm_off as u8,
        (set_bgm_off >> 8) as u8,
        driver_seg as u8,
        (driver_seg >> 8) as u8,
    ];
    let mut search_from = 0usize;
    while search_from.saturating_add(11) <= rom.len() {
        let rel = find_subslice(&rom[search_from..], &call_bytes)?;
        let call_pos = search_from + rel;
        if call_pos >= 6 && rom[call_pos - 6] == 0xb8 && rom[call_pos - 3] == 0xbb {
            let table_off = u16::from_le_bytes([rom[call_pos - 5], rom[call_pos - 4]]);
            let table_seg = u16::from_le_bytes([rom[call_pos - 2], rom[call_pos - 1]]);
            return Some((table_seg, table_off));
        }
        search_from = call_pos + 1;
    }
    None
}

/// Find `mov ax, seg; mov es, ax; shl si,1; shl si,1; mov ax,[es:si+off]; mov bx,[es:si+off+2]; call driver_seg:play_sfx_off`.
fn find_sfx_table_call(rom: &[u8], driver_seg: u16, play_sfx_off: u16) -> Option<(u16, u16)> {
    let call_bytes = [
        0x9a,
        play_sfx_off as u8,
        (play_sfx_off >> 8) as u8,
        driver_seg as u8,
        (driver_seg >> 8) as u8,
    ];
    let mut search_from = 0usize;
    while search_from.saturating_add(24) <= rom.len() {
        let rel = find_subslice(&rom[search_from..], &call_bytes)?;
        let call_pos = search_from + rel;
        if call_pos >= 19 {
            let p = &rom[call_pos - 19..call_pos];
            if p[0] == 0xb8
                && p[3] == 0x8e
                && p[4] == 0xc0
                && p[5] == 0xd1
                && p[6] == 0xe6
                && p[7] == 0xd1
                && p[8] == 0xe6
                && p[9] == 0x26
                && p[10] == 0x8b
                && p[11] == 0x84
                && p[14] == 0x26
                && p[15] == 0x8b
                && p[16] == 0x9c
            {
                let seg = u16::from_le_bytes([p[1], p[2]]);
                let off0 = u16::from_le_bytes([p[12], p[13]]);
                let off2 = u16::from_le_bytes([p[17], p[18]]);
                if off2 == off0.wrapping_add(2) {
                    return Some((seg, off0));
                }
            }
        }
        search_from = call_pos + 1;
    }
    None
}

fn scan_far_ptr_table(seg: &[u8], expected_seg: u16, table_off: u16) -> Vec<u16> {
    let mut entries = Vec::new();
    let mut first_target: Option<usize> = None;
    let mut pos = usize::from(table_off);
    for _ in 0..MAX_TABLE_ENTRIES {
        if let Some(limit) = first_target {
            if pos >= limit {
                break;
            }
        }
        let Some(off) = read_u16_le(seg, pos) else {
            break;
        };
        let Some(entry_seg) = read_u16_le(seg, pos + 2) else {
            break;
        };
        if entry_seg != expected_seg || usize::from(off) >= seg.len() || off < table_off.wrapping_add(4) {
            break;
        }
        if first_target.is_none() {
            first_target = Some(usize::from(off));
        }
        entries.push(off);
        pos += 4;
    }
    entries
}

/// Auto-detect the far-pointer envelope PSG driver in `rom` and enumerate all
/// structurally validated BGM and SFX tracks.
pub fn discover_far_psg(rom: &[u8]) -> Result<FarPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for far-pointer PSG driver".into()));
    }
    let geometry = RomGeometry::new(rom.len())?;

    let mut search_from = 0usize;
    while search_from.saturating_add(PITCH_TABLE_LEN * 2) <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], &PITCH_TABLE_PREFIX) else {
            break;
        };
        let pitch_file_off = search_from + rel;
        search_from = pitch_file_off + 1;

        if pitch_file_off.saturating_add(PITCH_TABLE_LEN * 2) > rom.len() {
            break;
        }
        let mut pitch_table = [0u16; PITCH_TABLE_LEN];
        let mut monotonic = true;
        let mut prev = 0u16;
        for (i, slot) in pitch_table.iter_mut().enumerate() {
            let Some(val) = read_u16_le(rom, pitch_file_off + i * 2) else {
                monotonic = false;
                break;
            };
            if val > 0x07ff || (i > 0 && val < prev) {
                monotonic = false;
                break;
            }
            prev = val;
            *slot = val;
        }
        if !monotonic {
            continue;
        }

        let tempo_end = pitch_file_off
            .saturating_add(MAX_TEMPO_SIG_DISTANCE)
            .min(rom.len());
        if find_subslice(&rom[pitch_file_off..tempo_end], &TEMPO_DIVISOR_SIG).is_none() {
            continue;
        }

        // Map pitch_file_off to its WonderSwan linear address in the fixed ROM window.
        let from_end = rom.len() - pitch_file_off;
        if from_end > 0xc0000 {
            continue;
        }
        let linear = 0x100000usize - from_end;
        let driver_seg = ((linear >> 4) & 0xf000) as u16;
        let pitch_off = (linear & 0xffff) as u16;

        let set_bgm_off = pitch_off.wrapping_add(SET_BGM_TABLE_REL);
        let play_sfx_off = pitch_off.wrapping_add(PLAY_SFX_REL);

        let Some((data_segment, bgm_table_off)) =
            find_bgm_table_call(rom, driver_seg, set_bgm_off)
        else {
            continue;
        };

        let Some(seg_file_off) =
            geometry.address_to_file_offset(u32::from(data_segment) << 4, BankState::RESET)
        else {
            continue;
        };
        if seg_file_off >= rom.len() {
            continue;
        }
        let seg_end = seg_file_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_file_off..seg_end];

        let mut tracks = Vec::new();

        // Parse 3-channel BGM table.
        for song_off in scan_far_ptr_table(seg, data_segment, bgm_table_off) {
            let base = usize::from(song_off);
            if base.saturating_add(6) > seg.len() {
                continue;
            }
            let mut ch_offsets = [None; 3];
            let mut any_valid = false;
            let mut all_valid = true;
            let mut has_loop = false;
            for (c, slot) in ch_offsets.iter_mut().enumerate() {
                let rel_off = u16::from_le_bytes([seg[base + c * 2], seg[base + c * 2 + 1]]);
                if rel_off == 0 {
                    continue;
                }
                let Some(abs_off) = song_off.checked_add(rel_off) else {
                    all_valid = false;
                    break;
                };
                let (valid, ch_loop) = validate_sequence(seg, abs_off);
                if !valid {
                    all_valid = false;
                    break;
                }
                *slot = Some(abs_off);
                any_valid = true;
                has_loop |= ch_loop;
            }
            if any_valid && all_valid {
                tracks.push(FarPsgTrack {
                    is_sfx: false,
                    entry_offset: song_off,
                    channel_offsets: ch_offsets,
                    has_loop,
                });
            }
        }

        // Parse 1-channel SFX table (if present in the same data segment).
        if let Some((sfx_seg, sfx_table_off)) = find_sfx_table_call(rom, driver_seg, play_sfx_off) {
            if sfx_seg == data_segment {
                for sfx_off in scan_far_ptr_table(seg, data_segment, sfx_table_off) {
                    let (valid, has_loop) = validate_sequence(seg, sfx_off);
                    if valid {
                        tracks.push(FarPsgTrack {
                            is_sfx: true,
                            entry_offset: sfx_off,
                            channel_offsets: [Some(sfx_off), None, None],
                            has_loop,
                        });
                    }
                }
            }
        }

        if !tracks.is_empty() {
            return Ok(FarPsgDiscovery {
                data_segment,
                segment_file_offset: seg_file_off,
                pitch_table,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no far-pointer envelope PSG sound driver found".into(),
    ))
}

#[derive(Debug, Clone)]
struct ChannelState {
    ptr: Option<u16>,
    loop_ptr: u16,
    dur_rem: u8,
    gate_rem: u8,
    last_dur: u8,
    last_gate: u8,
    base_vol: u8,
    pan_l: u8,
    pan_r: u8,
    base_pitch: u16,
    env_table: [u8; 16],
    env_idx: usize,
    lfo_table: [i8; 16],
    lfo_idx: usize,
    lfo_delay_init: u8,
    lfo_delay_rem: u8,
    /// Bit 0: env_en, Bit 2: lfo_en, Bit 3: lfo_loop, Bit 4: note_active.
    flags: u8,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            ptr: None,
            loop_ptr: 0,
            dur_rem: 0,
            gate_rem: 0,
            last_dur: 0,
            last_gate: 0,
            base_vol: 0xff,
            pan_l: 0x10,
            pan_r: 0x10,
            base_pitch: 0,
            env_table: [0x0f; 16],
            env_idx: 0,
            lfo_table: [0; 16],
            lfo_idx: 0,
            lfo_delay_init: 0,
            lfo_delay_rem: 0,
            flags: 0,
        }
    }
}

struct DriverSim<'a> {
    seg: &'a [u8],
    pitch_table: [u16; PITCH_TABLE_LEN],
    channels: [ChannelState; 4],
    wave_ram: [u8; 64],
    snd_ctrl: u8,
    snd_noise: u8,
    ch_vol_hw: [u8; 4],
    ch_pitch_hw: [u16; 4],
    tempo_reload: u16,
    loop_enabled: bool,
    events: Vec<CycleEvent>,
}

impl<'a> DriverSim<'a> {
    fn new(seg: &'a [u8], pitch_table: [u16; PITCH_TABLE_LEN], loop_enabled: bool) -> Self {
        Self {
            seg,
            pitch_table,
            channels: core::array::from_fn(|_| ChannelState::default()),
            wave_ram: [0u8; 64],
            snd_ctrl: 0,
            snd_noise: 0,
            ch_vol_hw: [0u8; 4],
            ch_pitch_hw: [0u16; 4],
            tempo_reload: Self::compute_tempo_reload(DEFAULT_BPM),
            loop_enabled,
            events: Vec::with_capacity(4096),
        }
    }

    fn compute_tempo_reload(bpm: u8) -> u16 {
        let bpm = u32::from(bpm).max(1);
        ((15_000 + (bpm >> 1)) / bpm).clamp(1, 0xffff) as u16
    }

    fn push_port(&mut self, cycle: u64, port: u8, value: u8) {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Write { port, value },
            });
        }
    }

    fn push_waves(&mut self, cycle: u64) -> Result<()> {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Waves(WaveBank::decode(&self.wave_ram)?),
            });
        }
        Ok(())
    }

    fn write_pitch(&mut self, cycle: u64, ch: usize, pitch: u16) {
        let pitch = pitch & 0x07ff;
        if self.ch_pitch_hw[ch] != pitch {
            self.ch_pitch_hw[ch] = pitch;
            let base_port = 0x80u8 + (ch as u8) * 2;
            self.push_port(cycle, base_port, (pitch & 0xff) as u8);
            self.push_port(cycle, base_port + 1, ((pitch >> 8) & 0x07) as u8);
        }
    }

    fn scale_nibble(base: u8, env: u8, pan: u8) -> u8 {
        let prod = u32::from(base) * u32::from(env) * u32::from(pan);
        (prod / 240).min(15) as u8
    }

    fn update_volume(&mut self, cycle: u64, ch: usize) {
        let state = &self.channels[ch];
        let base_l = (state.base_vol >> 4) & 0x0f;
        let base_r = state.base_vol & 0x0f;
        let env_val = if (state.flags & 0x10) != 0 && (state.flags & 0x01) != 0 {
            state.env_table[state.env_idx.min(15)] & 0x0f
        } else {
            0x0f
        };
        let out_l = Self::scale_nibble(base_l, env_val, state.pan_l);
        let out_r = Self::scale_nibble(base_r, env_val, state.pan_r);
        let packed = (out_l << 4) | out_r;
        if self.ch_vol_hw[ch] != packed {
            self.ch_vol_hw[ch] = packed;
            self.push_port(cycle, 0x88 + ch as u8, packed);
        }
    }

    fn set_pan(&mut self, cycle: u64, ch: usize, raw_pan: u8) {
        let pan = if raw_pan == 0x7f { 0x80 } else { raw_pan };
        let signed = (pan.wrapping_sub(0x40) as i8) >> 2;
        let pan_l = (signed as i16 + 16).clamp(0, 32) as u8;
        let pan_r = (16 - signed as i16).clamp(0, 32) as u8;
        self.channels[ch].pan_l = pan_l;
        self.channels[ch].pan_r = pan_r;
        self.update_volume(cycle, ch);
    }

    fn key_on(&mut self, cycle: u64, ch: usize, note: u8) {
        let idx = usize::from(note).min(PITCH_TABLE_LEN - 1);
        let pitch = self.pitch_table[idx];
        self.channels[ch].base_pitch = pitch;
        self.write_pitch(cycle, ch, pitch);
        if self.channels[ch].gate_rem == 0 {
            self.channels[ch].lfo_delay_rem = self.channels[ch].lfo_delay_init;
            self.channels[ch].env_idx = 0;
            self.channels[ch].lfo_idx = 0;
            self.channels[ch].flags |= 0x10;
        }
        self.update_volume(cycle, ch);
        let mask = 1u8 << ch;
        if (self.snd_ctrl & mask) == 0 {
            self.snd_ctrl |= mask;
            self.push_port(cycle, 0x90, self.snd_ctrl);
        }
    }

    fn key_off(&mut self, cycle: u64, ch: usize) {
        self.channels[ch].flags &= !0x10;
        if self.ch_vol_hw[ch] != 0 {
            self.ch_vol_hw[ch] = 0;
            self.push_port(cycle, 0x88 + ch as u8, 0);
        }
        let mask = 1u8 << ch;
        if (self.snd_ctrl & mask) != 0 {
            self.snd_ctrl &= !mask;
            self.push_port(cycle, 0x90, self.snd_ctrl);
        }
    }

    fn tick_channel(&mut self, cycle: u64, ch: usize) -> Result<()> {
        let Some(mut ptr) = self.channels[ch].ptr else {
            return Ok(());
        };
        if self.channels[ch].gate_rem != 0 {
            self.channels[ch].gate_rem -= 1;
            if self.channels[ch].gate_rem == 0 {
                self.key_off(cycle, ch);
            }
        }
        if self.channels[ch].dur_rem != 0 {
            self.channels[ch].dur_rem -= 1;
            if self.channels[ch].dur_rem != 0 {
                return Ok(());
            }
        }

        for _ in 0..MAX_COMMANDS_PER_TICK {
            let Some(&op) = self.seg.get(usize::from(ptr)) else {
                self.channels[ch].ptr = None;
                self.key_off(cycle, ch);
                return Ok(());
            };
            ptr = ptr.wrapping_add(1);

            match op {
                0x00..=0x5f => {
                    let Some(&dur) = self.seg.get(usize::from(ptr)) else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    };
                    let Some(&gate) = self.seg.get(usize::from(ptr.wrapping_add(1))) else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    };
                    ptr = ptr.wrapping_add(2);
                    if gate != 0 {
                        self.key_on(cycle, ch, op);
                        self.channels[ch].gate_rem = gate;
                    }
                    self.channels[ch].dur_rem = dur;
                    self.channels[ch].last_dur = dur;
                    self.channels[ch].last_gate = gate;
                    if dur != 0 {
                        self.channels[ch].ptr = Some(ptr);
                        return Ok(());
                    }
                }
                0x60..=0xbf => {
                    let note = op - 0x60;
                    let dur = self.channels[ch].last_dur;
                    let gate = self.channels[ch].last_gate;
                    if gate != 0 {
                        self.key_on(cycle, ch, note);
                        self.channels[ch].gate_rem = gate;
                    }
                    self.channels[ch].dur_rem = dur;
                    if dur != 0 {
                        self.channels[ch].ptr = Some(ptr);
                        return Ok(());
                    }
                }
                0xc0..=0xdf => {}
                0xe0 => {
                    if let Some(off) = read_u16_le(self.seg, usize::from(ptr)) {
                        ptr = ptr.wrapping_add(2);
                        let src = usize::from(off);
                        if src.saturating_add(16) <= self.seg.len() {
                            self.channels[ch]
                                .env_table
                                .copy_from_slice(&self.seg[src..src + 16]);
                            self.channels[ch].flags |= 0x01;
                        }
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xe4 => {
                    if let Some(off) = read_u16_le(self.seg, usize::from(ptr)) {
                        ptr = ptr.wrapping_add(2);
                        let src = usize::from(off);
                        if src.saturating_add(16) <= self.seg.len() {
                            for (dst, &b) in self.channels[ch]
                                .lfo_table
                                .iter_mut()
                                .zip(&self.seg[src..src + 16])
                            {
                                *dst = b as i8;
                            }
                        }
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf0 => {
                    if let Some(&vol) = self.seg.get(usize::from(ptr)) {
                        ptr = ptr.wrapping_add(1);
                        self.channels[ch].base_vol = vol;
                        self.update_volume(cycle, ch);
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf1 => {
                    if let Some(&bpm) = self.seg.get(usize::from(ptr)) {
                        ptr = ptr.wrapping_add(1);
                        self.tempo_reload = Self::compute_tempo_reload(bpm);
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf2 => {
                    if let Some(off) = read_u16_le(self.seg, usize::from(ptr)) {
                        ptr = ptr.wrapping_add(2);
                        let src = usize::from(off);
                        if src.saturating_add(16) <= self.seg.len() {
                            let dst = ch * 16;
                            self.wave_ram[dst..dst + 16].copy_from_slice(&self.seg[src..src + 16]);
                            self.push_waves(cycle)?;
                        }
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf4 => {
                    if let Some(&delay) = self.seg.get(usize::from(ptr)) {
                        ptr = ptr.wrapping_add(1);
                        self.channels[ch].lfo_delay_init = delay;
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf5 => {
                    if let Some(&pan) = self.seg.get(usize::from(ptr)) {
                        ptr = ptr.wrapping_add(1);
                        self.set_pan(cycle, ch, pan);
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xf8 => {
                    self.channels[ch].flags |= 0x0c;
                }
                0xf9 => {
                    self.channels[ch].flags &= !0x04;
                }
                0xfa => {
                    self.channels[ch].flags |= 0x04;
                }
                0xfb => {
                    if let Some(&mode) = self.seg.get(usize::from(ptr)) {
                        ptr = ptr.wrapping_add(1);
                        if mode == 0xff {
                            self.snd_ctrl &= 0x7f;
                            self.push_port(cycle, 0x90, self.snd_ctrl);
                            self.snd_noise &= 0xef;
                            self.push_port(cycle, 0x8e, self.snd_noise);
                        } else {
                            self.snd_noise = (mode & 0x07) | 0x18;
                            self.push_port(cycle, 0x8e, self.snd_noise);
                            self.snd_ctrl |= 0x80;
                            self.push_port(cycle, 0x90, self.snd_ctrl);
                        }
                    } else {
                        self.channels[ch].ptr = None;
                        return Ok(());
                    }
                }
                0xfe => {
                    self.channels[ch].loop_ptr = ptr;
                }
                0xff => {
                    if ch == 3 || !self.loop_enabled {
                        self.channels[ch].ptr = None;
                        self.key_off(cycle, ch);
                        return Ok(());
                    }
                    ptr = self.channels[ch].loop_ptr;
                    self.channels[ch].ptr = Some(ptr);
                }
                _ => {}
            }
        }
        self.channels[ch].ptr = Some(ptr);
        Ok(())
    }

    fn tick_env(&mut self, cycle: u64, ch: usize) {
        if (self.channels[ch].flags & 0x01) == 0 {
            return;
        }
        self.channels[ch].env_idx = self.channels[ch].env_idx.saturating_add(1);
        if self.channels[ch].env_idx < 16 {
            self.update_volume(cycle, ch);
        } else {
            self.channels[ch].env_idx = 15;
        }
    }

    fn tick_lfo(&mut self, cycle: u64, ch: usize) {
        if (self.channels[ch].flags & 0x04) == 0 {
            return;
        }
        if self.channels[ch].lfo_delay_rem != 0 {
            self.channels[ch].lfo_delay_rem -= 1;
            return;
        }
        if self.channels[ch].lfo_idx >= 16 {
            self.channels[ch].lfo_idx = 0;
            if (self.channels[ch].flags & 0x08) == 0 {
                self.channels[ch].flags &= !0x04;
                return;
            }
        }
        let delta = i32::from(self.channels[ch].lfo_table[self.channels[ch].lfo_idx]);
        let pitch = (i32::from(self.channels[ch].base_pitch) + delta).clamp(0, 0x07f6) as u16;
        self.write_pitch(cycle, ch, pitch);
        self.channels[ch].lfo_idx += 1;
    }
}

/// Synthesize a single discovered far-pointer PSG track into a 16-bit stereo
/// 24 kHz PCM WAV buffer.
pub fn render_far_psg_track_wav(
    rom: &[u8],
    disc: &FarPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    if disc.segment_file_offset >= rom.len() {
        return Err(Error::Malformed(
            "far-pointer PSG segment exceeds ROM length".into(),
        ));
    }
    let seg_end = disc.segment_file_offset.saturating_add(0x10000).min(rom.len());
    let seg = &rom[disc.segment_file_offset..seg_end];

    let seconds = clamp_render_seconds(max_seconds);
    let max_hblanks = ((f64::from(seconds) * 12_000.0).round() as u64).clamp(1, 12_000 * 180);

    let loop_enabled = !track.is_sfx && track.has_loop;
    let mut sim = DriverSim::new(seg, disc.pitch_table, loop_enabled);

    // Initialize hardware output registers (matches driver reset).
    sim.push_port(0, 0x90, 0x00);
    sim.push_port(0, 0x8f, 0x08);
    sim.push_port(0, 0x91, 0x0f);

    if track.is_sfx {
        sim.channels[3].ptr = Some(track.entry_offset);
        sim.channels[3].loop_ptr = track.entry_offset;
    } else {
        for (c, &opt_off) in track.channel_offsets.iter().enumerate() {
            if let Some(off) = opt_off {
                sim.channels[c].ptr = Some(off);
                sim.channels[c].loop_ptr = off;
            }
        }
    }

    let mut bgm_counter: u16 = 0;
    let mut lfo_sfx_counter: u16 = if track.is_sfx { 0 } else { LFO_SFX_RELOAD };
    let mut env_counter: u16 = LFO_SFX_RELOAD;
    let mut idle_hblanks: u64 = 0;
    let mut simulated_hblanks: u64 = 0;

    for hb in 0..max_hblanks {
        let cycle = hb.saturating_mul(CYCLES_PER_HBLANK);
        if bgm_counter == 0 {
            bgm_counter = sim.tempo_reload;
            if !track.is_sfx {
                for ch in 0..3 {
                    sim.tick_channel(cycle, ch)?;
                }
            }
        } else {
            bgm_counter -= 1;
            if lfo_sfx_counter == 0 {
                lfo_sfx_counter = LFO_SFX_RELOAD;
                if track.is_sfx {
                    sim.tick_channel(cycle, 3)?;
                }
                let active_mask = sim.snd_ctrl;
                for ch in 0..4 {
                    if (active_mask & (1 << ch)) != 0 {
                        sim.tick_lfo(cycle, ch);
                    }
                }
            } else {
                lfo_sfx_counter -= 1;
                if env_counter == 0 {
                    env_counter = (sim.tempo_reload & 0x00ff).saturating_mul(12);
                    let active_mask = sim.snd_ctrl;
                    for ch in 0..4 {
                        if (active_mask & (1 << ch)) != 0 {
                            sim.tick_env(cycle, ch);
                        }
                    }
                } else {
                    env_counter -= 1;
                }
            }
        }

        simulated_hblanks = hb + 1;
        let any_active = sim.channels.iter().any(|c| c.ptr.is_some());
        if !any_active {
            idle_hblanks += 1;
            if idle_hblanks >= SILENCE_TAIL_HBLANKS {
                break;
            }
        } else {
            idle_hblanks = 0;
        }
    }

    let total_cycles = simulated_hblanks
        .checked_mul(CYCLES_PER_HBLANK)
        .ok_or_else(|| Error::Malformed("sound render cycle count overflow".into()))?;
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let frames = usize::try_from(total_cycles / 128)
        .map_err(|_| Error::Malformed("WAV frame count overflow".into()))?
        .clamp(1, max_allowed_frames);

    let events = sim.events;
    let pcm = render_cycles(&events, frames, CounterReload::NextPeriod)?;
    pcm.to_wav_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic 128 KiB ROM containing a valid far-pointer PSG driver
    /// signature, one 2-channel BGM, and one channel-4 noise SFX.
    fn synthetic_far_psg_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        // Linear mapping for 128 KiB ROM: file 0x00000..0x1FFFF -> 0xE0000..0xFFFFF.
        // Driver in segment 0xF000 (file 0x10000), data bank in segment 0xE000 (file 0x00000).
        let pitch_off: u16 = 0x0800;
        let pitch_file = 0x10000 + usize::from(pitch_off);

        // Write valid 88-entry pitch table (starting with PITCH_TABLE_PREFIX).
        rom[pitch_file..pitch_file + 16].copy_from_slice(&PITCH_TABLE_PREFIX);
        for i in 8..PITCH_TABLE_LEN {
            let val = (0x0380u16 + (i as u16) * 8).min(0x07f4);
            rom[pitch_file + i * 2..pitch_file + i * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        // Write tempo divisor instruction signature within +0x600.
        let tempo_file = pitch_file + 0x04a0;
        rom[tempo_file..tempo_file + TEMPO_DIVISOR_SIG.len()].copy_from_slice(&TEMPO_DIVISOR_SIG);

        // BGM registration call at file 0x12000 -> segment 0xE000, offset 0x0200.
        let set_bgm_off = pitch_off.wrapping_add(SET_BGM_TABLE_REL);
        let bgm_call = [
            0xb8,
            0x00,
            0x02, // mov ax, 0x0200
            0xbb,
            0x00,
            0xe0, // mov bx, 0xe000
            0x9a,
            set_bgm_off as u8,
            (set_bgm_off >> 8) as u8,
            0x00,
            0xf0, // call 0xf000:set_bgm_off
        ];
        rom[0x12000..0x12000 + bgm_call.len()].copy_from_slice(&bgm_call);

        // SFX lookup call at file 0x12040 -> segment 0xE000, offset 0x0100.
        let play_sfx_off = pitch_off.wrapping_add(PLAY_SFX_REL);
        let sfx_call = [
            0xb8,
            0x00,
            0xe0, // mov ax, 0xe000
            0x8e,
            0xc0, // mov es, ax
            0xd1,
            0xe6, // shl si, 1
            0xd1,
            0xe6, // shl si, 1
            0x26,
            0x8b,
            0x84,
            0x00,
            0x01, // mov ax, [es:si+0x0100]
            0x26,
            0x8b,
            0x9c,
            0x02,
            0x01, // mov bx, [es:si+0x0102]
            0x9a,
            play_sfx_off as u8,
            (play_sfx_off >> 8) as u8,
            0x00,
            0xf0, // call 0xf000:play_sfx_off
        ];
        rom[0x12040..0x12040 + sfx_call.len()].copy_from_slice(&sfx_call);

        // Data bank at file 0x00000 (segment 0xE000):
        // +0x0000: 16-byte volume envelope (decaying)
        for (i, slot) in rom.iter_mut().enumerate().take(16) {
            *slot = 15 - i as u8;
        }
        // +0x0050: 16-byte square wavetable
        for i in 0..8 {
            rom[0x50 + i] = 0xff;
        }
        // +0x00C0: 16-byte vibrato pitch-LFO table
        let lfo: [i8; 16] = [0, 1, 2, 1, 0, -1, -2, -1, 0, 1, 2, 1, 0, -1, -2, -1];
        for (i, &v) in lfo.iter().enumerate() {
            rom[0xc0 + i] = v as u8;
        }

        // SFX table at +0x0100: 1 entry pointing to +0x0104.
        rom[0x100..0x104].copy_from_slice(&[0x04, 0x01, 0x00, 0xe0]);
        let sfx_seq: &[u8] = &[
            0xf2, 0x50, 0x00, // wave @0x0050
            0xf0, 0xee, // vol L=14, R=14
            0xf5, 0x40, // center pan
            0xfb, 0x02, // noise mode 2
            0x20, 0x08, 0x06, // note 32, dur 8, gate 6
            0xfb, 0xff, // noise off
            0xff, // end
        ];
        rom[0x104..0x104 + sfx_seq.len()].copy_from_slice(sfx_seq);

        // BGM table at +0x0200: 1 entry pointing to +0x0204.
        rom[0x200..0x204].copy_from_slice(&[0x04, 0x02, 0x00, 0xe0]);
        let ch0_seq: &[u8] = &[
            0xf1, 0x78, // BPM 120
            0xf2, 0x50, 0x00, // wave @0x0050
            0xe0, 0x00, 0x00, // env @0x0000
            0xe4, 0xc0, 0x00, // lfo @0x00c0
            0xf4, 0x02, // lfo delay 2
            0xf8, // lfo loop on
            0xf0, 0xcc, // vol
            0xf5, 0x30, // pan
            0xfe, // loop marker
            0x24, 0x10, 0x0c, // note 36, dur 16, gate 12
            0x88, // shorthand note 40 (0x60 + 0x28)
            0xff, // loop/end
        ];
        let ch1_seq: &[u8] = &[
            0xf2, 0x50, 0x00, 0xf0, 0xaa, 0xf5, 0x50, 0x18, 0x10, 0x0c, 0xff,
        ];
        let ch0_rel: u16 = 6;
        let ch1_rel: u16 = 6 + ch0_seq.len() as u16;
        rom[0x204..0x206].copy_from_slice(&ch0_rel.to_le_bytes());
        rom[0x206..0x208].copy_from_slice(&ch1_rel.to_le_bytes());
        rom[0x208..0x20a].copy_from_slice(&0u16.to_le_bytes());
        rom[0x20a..0x20a + ch0_seq.len()].copy_from_slice(ch0_seq);
        let ch1_start = 0x20a + ch0_seq.len();
        rom[ch1_start..ch1_start + ch1_seq.len()].copy_from_slice(ch1_seq);

        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_far_psg_bgm_and_sfx() {
        let rom = synthetic_far_psg_rom();
        let disc = discover_far_psg(&rom).expect("synthetic far-psg ROM should discover");
        assert_eq!(disc.data_segment, 0xe000);
        assert_eq!(disc.segment_file_offset, 0);
        assert_eq!(disc.tracks.len(), 2);
        assert!(!disc.tracks[0].is_sfx);
        assert!(disc.tracks[0].has_loop);
        assert!(disc.tracks[1].is_sfx);

        // Render BGM (track 0) and SFX (track 1) and verify non-silent valid WAVs.
        for track_idx in 0..2 {
            let wav = render_far_psg_track_wav(&rom, &disc, track_idx, 2.0)
                .expect("track should render to WAV");
            assert!(wav.len() > 44);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            let samples: Vec<i16> = wav[44..]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            let peak = samples.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
            assert!(peak > 500, "track {track_idx} should produce audible signal, peak={peak}");
        }
    }

    #[test]
    fn rejects_empty_and_zeroed_roms() {
        assert!(discover_far_psg(&[]).is_err());
        assert!(discover_far_psg(&vec![0u8; 0x20000]).is_err());
    }
}
