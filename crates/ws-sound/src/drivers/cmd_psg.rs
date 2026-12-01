//! Command-table 4-channel PSG sound driver discovery and bounded preview synthesis.
//!
//! Architecture:
//! - Pure 4-channel WonderSwan PSG driver (channels 1-4, with Ch3 hardware sweep
//!   and Ch4 LFSR noise/percussion; no Sound DMA or Ch2 PCM voice streaming).
//! - 6 prioritized logical sequencer slots (`0..6`) ticked once per VBlank
//!   (`40,704` CPU cycles, ~75.47 Hz) with a fractional `(tempo + 1) / 256`
//!   accumulator for BGM slots (`tempo != 0`) and 1:1 VBlank stepping for SFX
//!   slots (`tempo == 0`).
//! - Shared 64 KiB data segment holding a 12-TET 11-bit period table, a 16-bit
//!   song pointer table, song headers, 4-byte Ch4 percussion descriptors, and
//!   pointer-linked volume and pitch envelope streams.

use crate::hardware::{CPU_HZ, OUTPUT_HZ};
use crate::preview::{
    clamp_render_seconds, DiscoveredTrack, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS,
    PREVIEW_MAX_EVENTS,
};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};
use ws_rom::{BankState, RomGeometry};

/// Maximum number of logical sequencer slots in the driver.
const SLOT_COUNT: usize = 6;
/// Maximum song table entries accepted during discovery.
const MAX_SONG_ENTRIES: usize = 256;
/// Maximum non-blocking commands executed per slot per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum pointer-chasing hops when resolving an envelope loop (`0x00, ptr16`).
const MAX_ENV_LOOP_HOPS: usize = 16;
/// Maximum sequence bytes scanned when checking for a loop opcode (`0xF0`).
const MAX_LOOP_SCAN_BYTES: usize = 4096;
/// Brief silence tail (in VBlank ticks) appended after all slots finish.
const SILENCE_TAIL_TICKS: u32 = 15;
/// Standard 12-TET 11-bit period table prefix (first 8 entries = 16 bytes) used
/// to locate banked ROM0/ROM1 data segments when `data_segment < 0x4000`.
const PITCH_TABLE_PREFIX_STD: [u8; 16] = [
    0x4d, 0x00, 0xbb, 0x00, 0x24, 0x01, 0x86, 0x01, 0xe3, 0x01, 0x3b, 0x02, 0x8e, 0x02, 0xdc, 0x02,
];
/// Shifted 12-TET 11-bit period table prefix (early revision, starts at +2 semitones).
const PITCH_TABLE_PREFIX_ALT: [u8; 16] = [
    0x24, 0x01, 0x86, 0x01, 0xe3, 0x01, 0x3b, 0x02, 0x8e, 0x02, 0xdc, 0x02, 0x26, 0x03, 0x6c, 0x03,
];
/// Default fallback 50% duty square waveform (16 bytes = 32 4-bit samples).
const DEFAULT_SQUARE_WAVE: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

/// One active slot/channel descriptor inside a song header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmdPsgChannel {
    /// Logical sequencer slot (`0..6`, lower index has higher priority).
    pub slot: u8,
    /// Target WonderSwan PSG hardware channel (`0..4`).
    pub hw_channel: u8,
    /// Sequence stream offset within `data_segment`.
    pub stream_offset: u16,
}

/// One discovered BGM or SFX entry in a command-table PSG data segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdPsgTrack {
    /// Offset of the song header within `data_segment`.
    pub header_offset: u16,
    /// Initial tempo byte (`0` = SFX mode ticking every VBlank; `1..=255` = BGM).
    pub tempo: u8,
    /// Slot/channel descriptors declared in the song header.
    pub channels: Vec<CmdPsgChannel>,
    /// Whether any channel stream contains an explicit jump (`0xF0`).
    pub has_loop: bool,
}

/// Complete discovery result for a command-table 4-channel PSG sound bank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdPsgDiscovery {
    pub data_segment: u16,
    pub segment_file_offset: usize,
    pub song_table_offset: u16,
    pub pitch_table_offset: u16,
    pub noise_table_offset: u16,
    pub vol_env_table_offset: u16,
    pub pitch_env_table_offset: Option<u16>,
    pub noise_base: u8,
    pub cmd_base: u8,
    pub tracks: Vec<CmdPsgTrack>,
}

impl CmdPsgDiscovery {
    /// Convert discovered tracks into the shared `preview::DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let mut chs: Vec<u8> = t.channels.iter().map(|c| c.hw_channel).collect();
            chs.sort_unstable();
            chs.dedup();
            let track_count = t.channels.len().max(1) as u16;
            let (kind, name, estimated_seconds) = if t.tempo == 0 {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 2.0f32)
            } else {
                bgm_num += 1;
                let est = if t.has_loop { 30.0f32 } else { 15.0f32 };
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), est)
            };
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: self
                    .segment_file_offset
                    .saturating_add(usize::from(t.header_offset)),
                first_track: idx as u16,
                track_count,
                channels: chs,
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let b0 = *buf.get(off)?;
    let b1 = *buf.get(off.checked_add(1)?)?;
    Some(u16::from_le_bytes([b0, b1]))
}

/// Locate the 22-byte opcode-dispatch core inside the driver's tick routine:
/// `mov al, es:[di]; inc di; cmp al, 0x80; jb ..; je ..; cmp al, cmd_base; jb ..; sub al, cmd_base; mov ah, 0; add ax, ax; push di; mov di, imm16`.
fn find_dispatch_sig(rom: &[u8], start: usize) -> Option<(usize, u8)> {
    const SIG_LEN: usize = 22;
    if start.saturating_add(SIG_LEN) > rom.len() {
        return None;
    }
    for i in start..=rom.len() - SIG_LEN {
        let w = &rom[i..i + SIG_LEN];
        if w[0] == 0x26
            && w[1] == 0x8a
            && w[2] == 0x05
            && w[3] == 0x47
            && w[4] == 0x3c
            && w[5] == 0x80
            && w[6] == 0x72
            && w[8] == 0x74
            && w[10] == 0x3c
            && w[12] == 0x72
            && w[14] == 0x2c
            && w[11] == w[15]
            && w[11] >= 0xd0
            && w[11] <= 0xf0
            && w[16] == 0xb4
            && w[17] == 0x00
            && w[18] == 0x03
            && w[19] == 0xc0
            && w[20] == 0x57
            && w[21] == 0xbf
        {
            return Some((i, w[11]));
        }
    }
    None
}

/// Extract `(song_table_offset, data_segment)` from the play-song routine preceding `disp`:
/// `dec al; mov ah, 0; add ax, ax; mov si, song_tbl; add si, ax; mov ax, data_seg; mov ds, ax`.
fn find_play_song_params(window: &[u8]) -> Option<(u16, u16)> {
    const PAT_LEN: usize = 16;
    if window.len() < PAT_LEN {
        return None;
    }
    for i in (0..=window.len() - PAT_LEN).rev() {
        let w = &window[i..i + PAT_LEN];
        if w[0] == 0xfe
            && w[1] == 0xc8
            && w[2] == 0xb4
            && w[3] == 0x00
            && w[4] == 0x03
            && w[5] == 0xc0
            && w[6] == 0xbe
            && w[9] == 0x03
            && w[10] == 0xf0
            && w[11] == 0xb8
            && w[14] == 0x8e
            && w[15] == 0xd8
        {
            let song_tbl = u16::from_le_bytes([w[7], w[8]]);
            let data_seg = u16::from_le_bytes([w[12], w[13]]);
            return Some((song_tbl, data_seg));
        }
    }
    None
}

/// Verify the tick routine's `ES` load (`mov ax, 0; mov ds, ax; mov ax, tick_seg; mov es, ax`).
fn find_tick_es_segment(window: &[u8]) -> Option<u16> {
    const PAT_LEN: usize = 10;
    if window.len() < PAT_LEN {
        return None;
    }
    for i in (0..=window.len() - PAT_LEN).rev() {
        let w = &window[i..i + PAT_LEN];
        if w[0] == 0xb8
            && w[1] == 0x00
            && w[2] == 0x00
            && w[3] == 0x8e
            && w[4] == 0xd8
            && w[5] == 0xb8
            && w[8] == 0x8e
            && w[9] == 0xc0
        {
            return Some(u16::from_le_bytes([w[6], w[7]]));
        }
    }
    None
}

/// Extract `pitch_table_offset` from `push di; mov di, imm16; mov al, ch; sub al, 0x81`.
fn find_pitch_table_offset(window: &[u8]) -> Option<u16> {
    const PAT_LEN: usize = 8;
    if window.len() < PAT_LEN {
        return None;
    }
    for i in 0..=window.len() - PAT_LEN {
        let w = &window[i..i + PAT_LEN];
        if w[0] == 0x57
            && w[1] == 0xbf
            && w[4] == 0x8a
            && w[5] == 0xc5
            && w[6] == 0x2c
            && w[7] == 0x81
        {
            return Some(u16::from_le_bytes([w[2], w[3]]));
        }
    }
    None
}

/// Extract `(noise_table_offset, noise_base)` from
/// `mov di, imm16; mov al, ch; sub al, imm8; mov ah, 0; add ax, ax; add ax, ax; add di, ax`.
fn find_noise_table_params(window: &[u8]) -> Option<(u16, u8)> {
    const PAT_LEN: usize = 15;
    if window.len() < PAT_LEN {
        return None;
    }
    for i in 0..=window.len() - PAT_LEN {
        let w = &window[i..i + PAT_LEN];
        if w[0] == 0xbf
            && w[3] == 0x8a
            && w[4] == 0xc5
            && w[5] == 0x2c
            && w[7] == 0xb4
            && w[8] == 0x00
            && w[9] == 0x03
            && w[10] == 0xc0
            && w[11] == 0x03
            && w[12] == 0xc0
            && w[13] == 0x03
            && w[14] == 0xf8
        {
            let off = u16::from_le_bytes([w[1], w[2]]);
            let noise_base = w[6];
            return Some((off, noise_base));
        }
    }
    None
}

/// Extract envelope table offset from
/// `mov di, imm16; add di, ax; mov ax, es:[di]; mov [si+field_off], ax`.
fn find_env_table_offset(window: &[u8], field_off: u8) -> Option<u16> {
    const PAT_LEN: usize = 11;
    if window.len() < PAT_LEN {
        return None;
    }
    for i in 0..=window.len() - PAT_LEN {
        let w = &window[i..i + PAT_LEN];
        if w[0] == 0xbf
            && w[3] == 0x03
            && w[4] == 0xf8
            && w[5] == 0x26
            && w[6] == 0x8b
            && w[7] == 0x05
            && w[8] == 0x89
            && w[9] == 0x44
            && w[10] == field_off
        {
            return Some(u16::from_le_bytes([w[1], w[2]]));
        }
    }
    None
}

/// Resolve `data_segment` to a file offset in `rom`, supporting both fixed ROM
/// segments (`>= 0x4000`) and banked ROM0/ROM1 windows (`0x2000`/`0x3000`).
fn resolve_data_segment_offset(
    rom: &[u8],
    geometry: &RomGeometry,
    data_segment: u16,
    pitch_table_offset: u16,
) -> Option<usize> {
    if data_segment >= 0x4000 {
        let linear = u32::from(data_segment) << 4;
        return geometry.address_to_file_offset(linear, BankState::RESET);
    }
    if data_segment != 0x2000 && data_segment != 0x3000 {
        return None;
    }
    let pitch_off = usize::from(pitch_table_offset);
    let mut bank_base = 0usize;
    while bank_base < rom.len() {
        let p = bank_base.saturating_add(pitch_off);
        if p.saturating_add(16) <= rom.len() {
            let slice = &rom[p..p + 16];
            if slice == PITCH_TABLE_PREFIX_STD || slice == PITCH_TABLE_PREFIX_ALT {
                return Some(bank_base);
            }
        }
        bank_base = bank_base.saturating_add(0x10000);
    }
    None
}

/// Lightweight scan of a channel stream to detect an explicit jump (`0xF0`).
fn stream_has_loop(seg: &[u8], start: u16, cmd_base: u8, has_ext: bool) -> bool {
    let mut pos = usize::from(start);
    let limit = pos.saturating_add(MAX_LOOP_SCAN_BYTES).min(seg.len());
    while pos < limit {
        let b = seg[pos];
        pos += 1;
        if b < 0x80 {
            continue;
        }
        if b < cmd_base {
            // Rest / note / percussion: optional duration byte < 0x80.
            if let Some(&next) = seg.get(pos) {
                if next < 0x80 {
                    pos += 1;
                }
            }
            continue;
        }
        if b == 0xf0 {
            return true;
        }
        if b == 0xf1 || (b == 0xf2 && !has_ext) {
            return false;
        }
        if b == 0xf2 {
            pos = pos.saturating_add(2);
            continue;
        }
        let rel = b - cmd_base;
        match rel {
            0 | 1 | 3 | 4 | 5 => pos = pos.saturating_add(1),
            2 => pos = pos.saturating_add(16),
            6..=8 if has_ext => pos = pos.saturating_add(1),
            _ => {}
        }
    }
    false
}

/// Auto-detect the command-table 4-channel PSG driver in `rom` and enumerate
/// all structurally validated BGM and SFX tracks.
pub fn discover_cmd_psg(rom: &[u8]) -> Result<CmdPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for command-table PSG driver".into(),
        ));
    }
    let geometry = RomGeometry::new(rom.len())?;

    let mut search_from = 0usize;
    while let Some((disp_pos, cmd_base)) = find_dispatch_sig(rom, search_from) {
        search_from = disp_pos.saturating_add(1);

        let before_start = disp_pos.saturating_sub(0x180);
        let after_end = disp_pos.saturating_add(0x380).min(rom.len());
        let w_before = &rom[before_start..disp_pos];
        let w_after = &rom[disp_pos..after_end];

        let Some((song_table_offset, data_segment)) = find_play_song_params(w_before) else {
            continue;
        };
        let Some(tick_segment) = find_tick_es_segment(w_before) else {
            continue;
        };
        if tick_segment != data_segment {
            continue;
        }
        let Some(pitch_table_offset) = find_pitch_table_offset(w_after) else {
            continue;
        };
        let Some((noise_table_offset, noise_base)) = find_noise_table_params(w_after) else {
            continue;
        };
        if noise_base <= 0x81 || noise_base >= cmd_base {
            continue;
        }
        let Some(vol_env_table_offset) = find_env_table_offset(w_after, 0x08) else {
            continue;
        };
        let pitch_env_table_offset = find_env_table_offset(w_after, 0x11);

        let Some(seg_file_off) =
            resolve_data_segment_offset(rom, &geometry, data_segment, pitch_table_offset)
        else {
            continue;
        };
        if seg_file_off >= rom.len() {
            continue;
        }
        let seg_end = seg_file_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_file_off..seg_end];

        // Cap the song pointer table at any adjacent metadata table placed after it.
        let mut table_limit = seg.len();
        for &tbl_off in &[
            Some(vol_env_table_offset),
            pitch_env_table_offset,
            Some(noise_table_offset),
        ] {
            if let Some(off) = tbl_off {
                if off > song_table_offset {
                    table_limit = table_limit.min(usize::from(off));
                }
            }
        }

        let has_ext = pitch_env_table_offset.is_some();
        let mut tracks = Vec::new();
        let mut pos = usize::from(song_table_offset);
        while pos.saturating_add(2) <= table_limit && tracks.len() < MAX_SONG_ENTRIES {
            let Some(hdr_off) = read_u16_le(seg, pos) else {
                break;
            };
            if hdr_off < song_table_offset.saturating_add(2) || usize::from(hdr_off) >= seg.len() {
                break;
            }
            let hp_start = usize::from(hdr_off);
            if hp_start.saturating_add(3) > seg.len() {
                break;
            }
            let tempo = seg[hp_start];
            let mut hp = hp_start + 2;
            let mut channels = Vec::new();
            let mut valid = true;
            while hp < seg.len() && channels.len() <= SLOT_COUNT {
                let slot = seg[hp];
                if slot == 0xff {
                    break;
                }
                if usize::from(slot) >= SLOT_COUNT || hp.saturating_add(4) > seg.len() {
                    valid = false;
                    break;
                }
                let hw_channel = seg[hp + 1];
                let stream_offset = u16::from_le_bytes([seg[hp + 2], seg[hp + 3]]);
                if hw_channel >= 4 || usize::from(stream_offset) >= seg.len() {
                    valid = false;
                    break;
                }
                channels.push(CmdPsgChannel {
                    slot,
                    hw_channel,
                    stream_offset,
                });
                hp += 4;
            }
            if !valid || hp >= seg.len() || seg[hp] != 0xff || channels.is_empty() {
                break;
            }

            table_limit = table_limit.min(hp_start);
            let has_loop = channels
                .iter()
                .any(|c| stream_has_loop(seg, c.stream_offset, cmd_base, has_ext));
            tracks.push(CmdPsgTrack {
                header_offset: hdr_off,
                tempo,
                channels,
                has_loop,
            });
            pos += 2;
        }

        if !tracks.is_empty() {
            return Ok(CmdPsgDiscovery {
                data_segment,
                segment_file_offset: seg_file_off,
                song_table_offset,
                pitch_table_offset,
                noise_table_offset,
                vol_env_table_offset,
                pitch_env_table_offset,
                noise_base,
                cmd_base,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no command-table PSG sound driver found".into(),
    ))
}

#[derive(Debug, Clone, Copy, Default)]
struct SlotState {
    /// `0` = inactive, `1` = SFX (every tick), `2` = BGM (tempo-gated).
    mode: u8,
    hw_channel: u8,
    dur_counter: u8,
    default_dur: u8,
    vol_env_id: u8,
    stream_ptr: u16,
    vol_env_ptr: u16,
    vol_env_timer: u8,
    base_volume: u8,
    cur_volume: u8,
    noise_pitch_delta: i8,
    /// Bit 15 indicates active noise pitch slide; bits 0..10 hold Ch4 period.
    noise_pitch: u16,
    pitch_env_id: u8,
    pitch_env_ptr: u16,
    pitch_env_timer: u8,
    base_pitch: u16,
    cur_pitch: u16,
    repeat_count: u8,
    transpose: u8,
}

struct CmdPsgSim<'a> {
    seg: &'a [u8],
    disc: &'a CmdPsgDiscovery,
    has_ext: bool,
    tempo: u8,
    tempo_accum: u8,
    slots: [SlotState; SLOT_COUNT],
    wave_ram: [u8; 64],
    snd_ctrl: u8,
    ch_vol_hw: [u8; 4],
    ch_pitch_hw: [u16; 4],
    events: Vec<CycleEvent>,
}

impl<'a> CmdPsgSim<'a> {
    fn new(seg: &'a [u8], disc: &'a CmdPsgDiscovery, track: &CmdPsgTrack) -> Result<Self> {
        let mut wave_ram = [0u8; 64];
        for ch in 0..4 {
            wave_ram[ch * 16..ch * 16 + 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }

        let mut slots = [SlotState::default(); SLOT_COUNT];
        let mode = if track.tempo == 0 { 1 } else { 2 };
        for ch in &track.channels {
            let idx = usize::from(ch.slot);
            if idx < SLOT_COUNT {
                slots[idx] = SlotState {
                    mode,
                    hw_channel: ch.hw_channel & 3,
                    dur_counter: 1,
                    default_dur: 1,
                    vol_env_id: 0,
                    stream_ptr: ch.stream_offset,
                    vol_env_ptr: 0,
                    vol_env_timer: 1,
                    base_volume: 0xff,
                    cur_volume: 0,
                    noise_pitch_delta: 0,
                    noise_pitch: 0,
                    pitch_env_id: 0,
                    pitch_env_ptr: 0,
                    pitch_env_timer: 1,
                    base_pitch: 0,
                    cur_pitch: 0,
                    repeat_count: 0,
                    transpose: 0,
                };
            }
        }

        let mut sim = Self {
            seg,
            disc,
            has_ext: disc.pitch_env_table_offset.is_some(),
            tempo: track.tempo,
            tempo_accum: 0,
            slots,
            wave_ram,
            snd_ctrl: 0,
            ch_vol_hw: [0u8; 4],
            ch_pitch_hw: [0xffffu16; 4],
            events: Vec::with_capacity(4096),
        };

        // Hardware reset matching driver initialization.
        sim.push_port(0, 0x91, 0x0d);
        sim.push_port(0, 0x8f, 0x10);
        sim.push_port(0, 0x90, 0x00);
        for port in 0x88u8..=0x8b {
            sim.push_port(0, port, 0x00);
        }
        sim.push_waves(0)?;
        Ok(sim)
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

    fn write_snd_ctrl(&mut self, cycle: u64, val: u8) {
        if self.snd_ctrl != val {
            self.snd_ctrl = val;
            self.push_port(cycle, 0x90, val);
        }
    }

    fn write_ch_vol(&mut self, cycle: u64, ch: usize, val: u8) {
        if self.ch_vol_hw[ch] != val {
            self.ch_vol_hw[ch] = val;
            self.push_port(cycle, 0x88 + ch as u8, val);
        }
    }

    fn write_ch_pitch(&mut self, cycle: u64, ch: usize, pitch: u16) {
        let pitch = pitch & 0x07ff;
        if self.ch_pitch_hw[ch] != pitch {
            self.ch_pitch_hw[ch] = pitch;
            let base = 0x80u8 + (ch as u8) * 2;
            self.push_port(cycle, base, (pitch & 0xff) as u8);
            self.push_port(cycle, base + 1, ((pitch >> 8) & 0x07) as u8);
        }
    }

    fn reload_envelopes(&mut self, slot_idx: usize) {
        let vol_id = self.slots[slot_idx].vol_env_id;
        let pitch_id = self.slots[slot_idx].pitch_env_id;
        self.slots[slot_idx].vol_env_timer = 1;
        self.slots[slot_idx].pitch_env_timer = 1;
        if vol_id != 0 {
            let entry_off = usize::from(self.disc.vol_env_table_offset)
                .saturating_add(usize::from(vol_id - 1) * 2);
            if let Some(ptr) = read_u16_le(self.seg, entry_off) {
                self.slots[slot_idx].vol_env_ptr = ptr;
            }
        }
        if let Some(penv_tbl) = self.disc.pitch_env_table_offset {
            if pitch_id != 0 {
                let entry_off =
                    usize::from(penv_tbl).saturating_add(usize::from(pitch_id - 1) * 2);
                if let Some(ptr) = read_u16_le(self.seg, entry_off) {
                    self.slots[slot_idx].pitch_env_ptr = ptr;
                }
            }
        }
    }

    fn update_vol_env(&mut self, slot_idx: usize) {
        let slot = &mut self.slots[slot_idx];
        if slot.vol_env_id == 0 && (slot.noise_pitch & 0x8000) == 0 {
            slot.cur_volume = slot.base_volume;
            return;
        }
        slot.vol_env_timer = slot.vol_env_timer.wrapping_sub(1);
        if slot.vol_env_timer != 0 {
            return;
        }
        let mut ptr = slot.vol_env_ptr;
        for _ in 0..MAX_ENV_LOOP_HOPS {
            let Some(&dur) = self.seg.get(usize::from(ptr)) else {
                return;
            };
            if dur != 0 {
                break;
            }
            let Some(next) = read_u16_le(self.seg, usize::from(ptr).saturating_add(1)) else {
                return;
            };
            ptr = next;
        }
        let Some(&dur) = self.seg.get(usize::from(ptr)) else {
            return;
        };
        let Some(&env_vol) = self.seg.get(usize::from(ptr).saturating_add(1)) else {
            return;
        };
        slot.vol_env_timer = dur;
        slot.vol_env_ptr = ptr.wrapping_add(2);

        let r_att = (slot.base_volume & 0x0f) ^ 0x0f;
        let r = (env_vol & 0x0f).saturating_sub(r_att);
        let l_att = ((slot.base_volume >> 4) & 0x0f) ^ 0x0f;
        let l = ((env_vol >> 4) & 0x0f).saturating_sub(l_att);
        slot.cur_volume = (l << 4) | r;
    }

    fn update_pitch_env(&mut self, slot_idx: usize) {
        if !self.has_ext {
            return;
        }
        let slot = &mut self.slots[slot_idx];
        if slot.pitch_env_id == 0 {
            slot.cur_pitch = slot.base_pitch;
            return;
        }
        slot.pitch_env_timer = slot.pitch_env_timer.wrapping_sub(1);
        if slot.pitch_env_timer != 0 {
            return;
        }
        let mut ptr = slot.pitch_env_ptr;
        for _ in 0..MAX_ENV_LOOP_HOPS {
            let Some(&dur) = self.seg.get(usize::from(ptr)) else {
                return;
            };
            if dur != 0 {
                break;
            }
            let Some(next) = read_u16_le(self.seg, usize::from(ptr).saturating_add(1)) else {
                return;
            };
            ptr = next;
        }
        let Some(&dur) = self.seg.get(usize::from(ptr)) else {
            return;
        };
        let Some(&raw_delta) = self.seg.get(usize::from(ptr).saturating_add(1)) else {
            return;
        };
        slot.pitch_env_timer = dur;
        slot.pitch_env_ptr = ptr.wrapping_add(2);
        let delta = i16::from(raw_delta as i8) as u16;
        slot.cur_pitch = slot.base_pitch.wrapping_add(delta);
    }

    fn tick(&mut self, cycle: u64) -> Result<()> {
        let sum = u16::from(self.tempo_accum) + 1 + u16::from(self.tempo);
        self.tempo_accum = sum as u8;
        let bgm_step = sum >= 256;

        let mut claimed = [false; 4];

        for slot_idx in 0..SLOT_COUNT {
            let mode = self.slots[slot_idx].mode;
            if mode == 0 {
                continue;
            }

            let mut ended = false;
            if mode == 1 || bgm_step {
                self.slots[slot_idx].dur_counter = self.slots[slot_idx].dur_counter.wrapping_sub(1);
                if self.slots[slot_idx].dur_counter == 0 {
                    ended = self.step_slot_stream(cycle, slot_idx, &claimed)?;
                }
            }
            if ended {
                continue;
            }

            self.update_vol_env(slot_idx);
            self.update_pitch_env(slot_idx);

            let ch = usize::from(self.slots[slot_idx].hw_channel & 3);
            if !claimed[ch] {
                claimed[ch] = true;
                let vol = self.slots[slot_idx].cur_volume;
                self.write_ch_vol(cycle, ch, vol);

                if self.has_ext {
                    let pitch = self.slots[slot_idx].cur_pitch;
                    self.write_ch_pitch(cycle, ch, pitch);
                }

                let np = self.slots[slot_idx].noise_pitch;
                if (np & 0x8000) != 0 {
                    let delta = i16::from(self.slots[slot_idx].noise_pitch_delta) as u16;
                    let mask = if self.has_ext { 0x07ff } else { 0x03ff };
                    let next_p = np.wrapping_add(delta) & mask;
                    self.write_ch_pitch(cycle, 3, next_p);
                    self.slots[slot_idx].noise_pitch = next_p | 0x8000;
                }
            }
        }
        Ok(())
    }

    /// Execute sequence commands for `slot_idx` until a note/rest/end consumes the tick.
    /// Returns `true` if the slot terminated (`0xF1` or out-of-bounds).
    fn step_slot_stream(
        &mut self,
        cycle: u64,
        slot_idx: usize,
        claimed: &[bool; 4],
    ) -> Result<bool> {
        let mut di = self.slots[slot_idx].stream_ptr;
        let cmd_base = self.disc.cmd_base;
        let noise_base = self.disc.noise_base;

        for _ in 0..MAX_COMMANDS_PER_TICK {
            let Some(&b) = self.seg.get(usize::from(di)) else {
                self.stop_slot(cycle, slot_idx, claimed);
                return Ok(true);
            };
            di = di.wrapping_add(1);

            if b < 0x80 {
                self.slots[slot_idx].default_dur = b;
                continue;
            }

            if b == 0x80 {
                // Rest
                let dur = match self.seg.get(usize::from(di)) {
                    Some(&d) if d < 0x80 => {
                        di = di.wrapping_add(1);
                        d
                    }
                    _ => self.slots[slot_idx].default_dur,
                };
                self.slots[slot_idx].dur_counter = dur;
                let ch = usize::from(self.slots[slot_idx].hw_channel & 3);
                if !claimed[ch] {
                    self.write_snd_ctrl(cycle, self.snd_ctrl & !(1u8 << ch));
                }
                self.slots[slot_idx].stream_ptr = di;
                self.reload_envelopes(slot_idx);
                return Ok(false);
            }

            if b < noise_base {
                // Melodic note (`0x81..noise_base`)
                let dur = match self.seg.get(usize::from(di)) {
                    Some(&d) if d < 0x80 => {
                        di = di.wrapping_add(1);
                        d
                    }
                    _ => self.slots[slot_idx].default_dur,
                };
                self.slots[slot_idx].dur_counter = dur;
                let ch = usize::from(self.slots[slot_idx].hw_channel & 3);

                if ch == 3 && !claimed[3] {
                    self.write_snd_ctrl(cycle, self.snd_ctrl & 0x7f);
                    self.slots[slot_idx].noise_pitch = 0;
                }

                if !claimed[ch] {
                    self.write_ch_vol(cycle, ch, 0);
                    let note_idx =
                        usize::from(b.wrapping_sub(0x81).wrapping_add(self.slots[slot_idx].transpose) & 0x7f);
                    let p_off = usize::from(self.disc.pitch_table_offset)
                        .saturating_add(note_idx * 2);
                    if let Some(period) = read_u16_le(self.seg, p_off) {
                        self.slots[slot_idx].base_pitch = period;
                        self.slots[slot_idx].cur_pitch = period;
                        self.write_ch_pitch(cycle, ch, period);
                    }
                    self.write_snd_ctrl(cycle, self.snd_ctrl | (1u8 << ch));
                }

                self.slots[slot_idx].stream_ptr = di;
                self.reload_envelopes(slot_idx);
                return Ok(false);
            }

            if b < cmd_base {
                // Ch4 noise / percussion note (`noise_base..cmd_base`)
                let dur = match self.seg.get(usize::from(di)) {
                    Some(&d) if d < 0x80 => {
                        di = di.wrapping_add(1);
                        d
                    }
                    _ => self.slots[slot_idx].default_dur,
                };
                self.slots[slot_idx].dur_counter = dur;
                self.slots[slot_idx].stream_ptr = di;

                let rec_off = usize::from(self.disc.noise_table_offset)
                    .saturating_add(usize::from(b - noise_base) * 4);
                let ch = usize::from(self.slots[slot_idx].hw_channel & 3);
                if let (Some(word0), Some(&delta), Some(&env_id)) = (
                    read_u16_le(self.seg, rec_off),
                    self.seg.get(rec_off.saturating_add(2)),
                    self.seg.get(rec_off.saturating_add(3)),
                ) {
                    if !claimed[ch] {
                        self.write_ch_vol(cycle, 3, 0);
                        let pitch = word0 & 0x07ff;
                        self.write_ch_pitch(cycle, 3, pitch);
                        self.slots[slot_idx].noise_pitch = pitch | 0x8000;
                        let noise_ctrl = ((word0 >> 13) as u8) | 0x18;
                        self.push_port(cycle, 0x8e, noise_ctrl);
                        self.write_snd_ctrl(cycle, self.snd_ctrl | 0x88);
                    }
                    self.slots[slot_idx].noise_pitch_delta = delta as i8;
                    self.slots[slot_idx].vol_env_timer = 1;
                    if env_id != 0 {
                        let e_off = usize::from(self.disc.vol_env_table_offset)
                            .saturating_add(usize::from(env_id - 1) * 2);
                        if let Some(ptr) = read_u16_le(self.seg, e_off) {
                            self.slots[slot_idx].vol_env_ptr = ptr;
                        }
                    }
                }
                return Ok(false);
            }

            // Control opcodes (`cmd_base..=0xff`)
            if b == 0xf0 {
                let Some(target) = read_u16_le(self.seg, usize::from(di)) else {
                    self.stop_slot(cycle, slot_idx, claimed);
                    return Ok(true);
                };
                di = target;
                continue;
            }
            if b == 0xf1 || (b == 0xf2 && !self.has_ext) {
                self.stop_slot(cycle, slot_idx, claimed);
                return Ok(true);
            }
            if b == 0xf2 {
                self.slots[slot_idx].repeat_count =
                    self.slots[slot_idx].repeat_count.wrapping_sub(1);
                if self.slots[slot_idx].repeat_count != 0 {
                    let Some(target) = read_u16_le(self.seg, usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = target;
                } else {
                    di = di.wrapping_add(2);
                }
                continue;
            }

            match b - cmd_base {
                0 => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.slots[slot_idx].vol_env_id = v;
                }
                1 => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.slots[slot_idx].base_volume = v;
                }
                2 => {
                    let src = usize::from(di);
                    if src.saturating_add(16) > self.seg.len() {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    }
                    let ch = usize::from(self.slots[slot_idx].hw_channel & 3);
                    self.wave_ram[ch * 16..ch * 16 + 16]
                        .copy_from_slice(&self.seg[src..src + 16]);
                    self.push_waves(cycle)?;
                    di = di.wrapping_add(16);
                }
                3 => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.push_port(cycle, 0x8c, v);
                    self.write_snd_ctrl(cycle, self.snd_ctrl & 0xbf);
                }
                4 => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.push_port(cycle, 0x8d, v);
                    self.write_snd_ctrl(cycle, self.snd_ctrl | 0x40);
                }
                5 => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.tempo = v;
                }
                6 if self.has_ext => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.slots[slot_idx].pitch_env_id = v;
                }
                7 if self.has_ext => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.slots[slot_idx].repeat_count = v;
                }
                8 if self.has_ext => {
                    let Some(&v) = self.seg.get(usize::from(di)) else {
                        self.stop_slot(cycle, slot_idx, claimed);
                        return Ok(true);
                    };
                    di = di.wrapping_add(1);
                    self.slots[slot_idx].transpose = v;
                }
                _ => {
                    // Unused control opcode: NOP.
                }
            }
        }

        self.slots[slot_idx].stream_ptr = di;
        Ok(false)
    }

    fn stop_slot(&mut self, cycle: u64, slot_idx: usize, claimed: &[bool; 4]) {
        self.slots[slot_idx].mode = 0;
        let ch = usize::from(self.slots[slot_idx].hw_channel & 3);
        if !claimed[ch] {
            self.write_ch_vol(cycle, ch, 0);
            self.write_snd_ctrl(cycle, self.snd_ctrl & !(1u8 << ch));
        }
    }
}

/// Synthesize a single discovered command-table PSG track into a 16-bit stereo
/// 24 kHz PCM WAV buffer.
pub fn render_cmd_psg_track_wav(
    rom: &[u8],
    disc: &CmdPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    if disc.segment_file_offset >= rom.len() {
        return Err(Error::Malformed(
            "command-table PSG segment exceeds ROM length".into(),
        ));
    }
    let seg_end = disc
        .segment_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seg = &rom[disc.segment_file_offset..seg_end];

    let seconds = clamp_render_seconds(max_seconds);
    let max_ticks = (((f64::from(seconds) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64)
        .round() as u32)
        .clamp(1, 20_000);

    let mut sim = CmdPsgSim::new(seg, disc, track)?;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0u32;

    for t in 0..max_ticks {
        let cycle = u64::from(t).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        sim.tick(cycle)?;
        simulated_ticks = t + 1;

        let any_active = sim.slots.iter().any(|s| s.mode != 0);
        if !any_active {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        } else {
            idle_ticks = 0;
        }
    }

    let total_cycles = u64::from(simulated_ticks)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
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

    /// Build a minimal 64 KiB synthetic ROM containing the command-table PSG
    /// code signature and a playable 2-track (1 BGM + 1 SFX) data bank.
    fn build_synthetic_rom(data_seg: u16, cmd_base: u8, noise_base: u8, has_ext: bool) -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000]; // 128 KiB (segments 0xE000 and 0xF000)

        // Place driver code in bank 0 (offset 0x0100..0x0600).
        let disp = 0x0260usize;
        let song_tbl: u16 = 0x00ac;
        let pitch_tbl: u16 = 0x0000;
        let vol_env_tbl: u16 = 0x0200;
        let pitch_env_tbl: u16 = 0x0220;
        let noise_tbl: u16 = 0x0240;

        // Play-song table load before dispatch.
        let play_off = disp - 0x100;
        let play_bytes: [u8; 16] = [
            0xfe,
            0xc8,
            0xb4,
            0x00,
            0x03,
            0xc0,
            0xbe,
            song_tbl as u8,
            (song_tbl >> 8) as u8,
            0x03,
            0xf0,
            0xb8,
            data_seg as u8,
            (data_seg >> 8) as u8,
            0x8e,
            0xd8,
        ];
        rom[play_off..play_off + play_bytes.len()].copy_from_slice(&play_bytes);

        // Tick ES load before dispatch.
        let tick_off = disp - 0x60;
        let tick_bytes: [u8; 10] = [
            0xb8,
            0x00,
            0x00,
            0x8e,
            0xd8,
            0xb8,
            data_seg as u8,
            (data_seg >> 8) as u8,
            0x8e,
            0xc0,
        ];
        rom[tick_off..tick_off + tick_bytes.len()].copy_from_slice(&tick_bytes);

        // Dispatch signature at `disp`.
        let disp_bytes: [u8; 22] = [
            0x26, 0x8a, 0x05, 0x47, 0x3c, 0x80, 0x72, 0x58, 0x74, 0x5c, 0x3c, cmd_base, 0x72, 0x0f,
            0x2c, cmd_base, 0xb4, 0x00, 0x03, 0xc0, 0x57, 0xbf,
        ];
        rom[disp..disp + disp_bytes.len()].copy_from_slice(&disp_bytes);

        // Pitch table load after dispatch.
        let p_off = disp + 0x80;
        let p_bytes: [u8; 8] = [
            0x57,
            0xbf,
            pitch_tbl as u8,
            (pitch_tbl >> 8) as u8,
            0x8a,
            0xc5,
            0x2c,
            0x81,
        ];
        rom[p_off..p_off + p_bytes.len()].copy_from_slice(&p_bytes);

        // Noise table load after dispatch.
        let n_off = disp + 0x100;
        let n_bytes: [u8; 15] = [
            0xbf,
            noise_tbl as u8,
            (noise_tbl >> 8) as u8,
            0x8a,
            0xc5,
            0x2c,
            noise_base,
            0xb4,
            0x00,
            0x03,
            0xc0,
            0x03,
            0xc0,
            0x03,
            0xf8,
        ];
        rom[n_off..n_off + n_bytes.len()].copy_from_slice(&n_bytes);

        // Volume envelope table load after dispatch.
        let ve_off = disp + 0x180;
        let ve_bytes: [u8; 11] = [
            0xbf,
            vol_env_tbl as u8,
            (vol_env_tbl >> 8) as u8,
            0x03,
            0xf8,
            0x26,
            0x8b,
            0x05,
            0x89,
            0x44,
            0x08,
        ];
        rom[ve_off..ve_off + ve_bytes.len()].copy_from_slice(&ve_bytes);

        // Optional pitch envelope table load after dispatch.
        if has_ext {
            let pe_off = disp + 0x1c0;
            let pe_bytes: [u8; 11] = [
                0xbf,
                pitch_env_tbl as u8,
                (pitch_env_tbl >> 8) as u8,
                0x03,
                0xf8,
                0x26,
                0x8b,
                0x05,
                0x89,
                0x44,
                0x11,
            ];
            rom[pe_off..pe_off + pe_bytes.len()].copy_from_slice(&pe_bytes);
        }

        // Data segment in bank 1 (offset 0x10000, corresponding to segment 0xF000 or banked 0x3000).
        let seg = &mut rom[0x10000..0x20000];
        seg[0..16].copy_from_slice(&PITCH_TABLE_PREFIX_STD);
        for i in 8..86usize {
            let period = (0x0300u16 + (i as u16) * 8).min(0x07f0);
            seg[i * 2..i * 2 + 2].copy_from_slice(&period.to_le_bytes());
        }

        // Song pointer table at 0x00ac: 2 entries (BGM @ 0x0300, SFX @ 0x0320).
        seg[0x00ac..0x00ae].copy_from_slice(&0x0300u16.to_le_bytes());
        seg[0x00ae..0x00b0].copy_from_slice(&0x0320u16.to_le_bytes());

        // Volume envelope #1 at 0x0260: hold 0xFF for 4 ticks, then 0x88 looping.
        seg[0x0200..0x0202].copy_from_slice(&0x0260u16.to_le_bytes());
        seg[0x0260..0x0267].copy_from_slice(&[0x04, 0xff, 0x08, 0x88, 0x00, 0x62, 0x02]);

        // Pitch envelope #1 at 0x0280: +4 for 2 ticks, -4 for 2 ticks, loop.
        seg[0x0220..0x0222].copy_from_slice(&0x0280u16.to_le_bytes());
        seg[0x0280..0x0287].copy_from_slice(&[0x02, 0x04, 0x02, 0xfc, 0x00, 0x80, 0x02]);

        // Noise percussion entry #0 at 0x0240: period 0x400, tap 3, delta +2, env #1.
        let word0: u16 = 0x0400 | (3u16 << 13);
        seg[0x0240..0x0242].copy_from_slice(&word0.to_le_bytes());
        seg[0x0242] = 0x02;
        seg[0x0243] = 0x01;

        // Track 0 (BGM, tempo 0x7f): slot 0 -> Ch0 @ 0x0400, slot 1 -> Ch3 @ 0x0440.
        seg[0x0300..0x030b].copy_from_slice(&[
            0x7f, 0x00, // tempo, reserved
            0x00, 0x00, 0x00, 0x04, // slot 0, ch 0, stream 0x0400
            0x01, 0x03, 0x40, 0x04, // slot 1, ch 3, stream 0x0440
            0xff,
        ]);

        // Track 1 (SFX, tempo 0x00): slot 4 -> Ch3 @ 0x0460.
        seg[0x0320..0x0327].copy_from_slice(&[
            0x00, 0x00, // tempo=0 (SFX), reserved
            0x04, 0x03, 0x60, 0x04, // slot 4, ch 3, stream 0x0460
            0xff,
        ]);

        // Stream 0x0400 (Ch0 melodic + inline wave + vol/pitch env + loop).
        let mut s0 = Vec::new();
        s0.push(cmd_base + 2);
        s0.extend_from_slice(&DEFAULT_SQUARE_WAVE);
        s0.extend_from_slice(&[cmd_base, 0x01, cmd_base + 1, 0xee]);
        if has_ext {
            s0.extend_from_slice(&[cmd_base + 6, 0x01, cmd_base + 8, 0x00]);
        }
        s0.extend_from_slice(&[0x08, 0x85, 0x89, 0x8c, 0x80, 0x04, 0xf0, 0x16, 0x04]);
        seg[0x0400..0x0400 + s0.len()].copy_from_slice(&s0);

        // Stream 0x0440 (Ch3 percussion hit + end).
        let s1 = [noise_base, 0x10, 0x80, 0x08, 0xf1];
        seg[0x0440..0x0440 + s1.len()].copy_from_slice(&s1);

        // Stream 0x0460 (SFX percussion hit + end).
        let s2 = [cmd_base + 1, 0xff, noise_base, 0x0c, 0xf1];
        seg[0x0460..0x0460 + s2.len()].copy_from_slice(&s2);

        rom
    }

    fn wav_peak_sample(wav: &[u8]) -> i16 {
        wav.get(44..)
            .unwrap_or(&[])
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).saturating_abs())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn discovers_and_renders_standard_variant() {
        let rom = build_synthetic_rom(0xf000, 0xe0, 0xd0, true);
        let disc = discover_cmd_psg(&rom).expect("should discover standard cmd-psg");
        assert_eq!(disc.data_segment, 0xf000);
        assert_eq!(disc.segment_file_offset, 0x10000);
        assert_eq!(disc.tracks.len(), 2);
        assert!(disc.tracks[0].has_loop);
        assert_eq!(disc.tracks[1].tempo, 0);

        let bgm_wav = render_cmd_psg_track_wav(&rom, &disc, 0, 1.5).expect("render BGM");
        assert_eq!(&bgm_wav[0..4], b"RIFF");
        assert!(wav_peak_sample(&bgm_wav) > 500, "BGM audio should be non-silent");

        let sfx_wav = render_cmd_psg_track_wav(&rom, &disc, 1, 1.0).expect("render SFX");
        assert_eq!(&sfx_wav[0..4], b"RIFF");
        assert!(wav_peak_sample(&sfx_wav) > 200, "SFX audio should be non-silent");

        // Verify top-level preview discovery and synthesis routing.
        let preview = crate::preview::discover_rom_sound(&rom).expect("preview discover");
        assert_eq!(preview.driver, "ws.sound.cmd-psg");
        assert_eq!(preview.tracks.len(), 2);
        let preview_wav =
            crate::preview::render_rom_track_wav(&rom, 0, 1.0).expect("preview render");
        assert_eq!(&preview_wav[0..4], b"RIFF");
        assert!(wav_peak_sample(&preview_wav) > 500);
    }

    #[test]
    fn discovers_extended_noise_and_banked_variants() {
        let ext_rom = build_synthetic_rom(0xf000, 0xe6, 0xca, true);
        let ext_disc = discover_cmd_psg(&ext_rom).expect("should discover extended-noise variant");
        assert_eq!(ext_disc.cmd_base, 0xe6);
        assert_eq!(ext_disc.noise_base, 0xca);
        let wav = render_cmd_psg_track_wav(&ext_rom, &ext_disc, 0, 1.0).expect("render ext");
        assert!(wav_peak_sample(&wav) > 500);

        let banked_rom = build_synthetic_rom(0x3000, 0xe0, 0xd0, false);
        let banked_disc = discover_cmd_psg(&banked_rom).expect("should discover banked early rev");
        assert_eq!(banked_disc.data_segment, 0x3000);
        assert_eq!(banked_disc.segment_file_offset, 0x10000);
        assert!(banked_disc.pitch_env_table_offset.is_none());
        let wav2 = render_cmd_psg_track_wav(&banked_rom, &banked_disc, 0, 1.0).expect("render banked");
        assert!(wav_peak_sample(&wav2) > 500);
    }

    #[test]
    fn rejects_empty_and_non_driver_roms() {
        assert!(discover_cmd_psg(&[]).is_err());
        assert!(discover_cmd_psg(&vec![0u8; 0x20000]).is_err());
    }
}
