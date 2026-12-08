//! 4-byte-record 4-channel PSG + Sound DMA driver (`ws.sound.action-dma-psg`).
//!
//! Architecture:
//! - Song table at `data_seg:song_tbl` stores `u16` header offsets.
//! - Each song header holds 4 relative `u16` offsets (`ch_off[i] = hdr + rel[i]`)
//!   for hardware channels `0..=3` (Ch `0..=2` wavetable tone, Ch `3` LFSR noise).
//! - Notes and rests (`b0 < 0x80`) are fixed 4-byte records `[note, dur, gate, vol]`;
//!   `note == 0` encodes a rest.
//! - Opcodes `0x80..0x93` control instruments (4-byte records pointing into a
//!   16-byte waveform bank plus envelope rates), per-nibble volume attenuation,
//!   Ch3 hardware sweep, vibrato, and 4-level nested loops; `0xFF` ends a channel.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
    DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Distinctive 25-byte per-nibble volume attenuation sequence:
/// `xor bh, bh; mov al, [bp+8]; mov ah, al; mov bl, [bp+0x16]; mov bh, bl;
///  mov cx, 0xf00f; and al, cl; and bl, cl; sub al, bl; jae +2; xor al, al`.
const VOL_ATTEN_SIG: [u8; 25] = [
    0x32, 0xff, 0x8a, 0x46, 0x08, 0x8a, 0xe0, 0x8a, 0x5e, 0x16, 0x8a, 0xfb, 0xb9, 0x0f, 0xf0, 0x22,
    0xc1, 0x22, 0xd9, 0x2a, 0xc3, 0x73, 0x02, 0x32, 0xc0,
];

/// Song-table index prefix: `dec bx; add bx, bx; add bx, <song_tbl:u16>`.
const SONG_TBL_PREFIX: [u8; 5] = [0x4b, 0x03, 0xdb, 0x81, 0xc3];

/// Instrument/wave copy prefix: `mov cx, ss; mov es, cx; mov si, <inst_tbl:u16>`.
const INST_WAVE_PREFIX: [u8; 5] = [0x8c, 0xd1, 0x8e, 0xc1, 0xbe];

/// Pitch lookup tail following `mov di, <pitch_off:u16>`: `shl bx, 1; mov ax, es:[bx+di]`.
const PITCH_LOOKUP_TAIL: [u8; 5] = [0xd1, 0xe3, 0x26, 0x8b, 0x01];

/// Pitch table length (note indices `0..128`).
const PITCH_TABLE_LEN: usize = 128;
/// Maximum song-table entries scanned.
const MAX_SONGS: usize = 128;
/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_OPCODES_PER_TICK: usize = 256;
/// Maximum nested loop stack depth.
const MAX_LOOP_DEPTH: usize = 4;
/// Silence tail in VBlank ticks after all channels finish.
const SILENCE_TAIL_TICKS: usize = 15;

/// One discovered 4-channel song entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionDmaTrack {
    pub index: usize,
    pub header_offset: usize,
    pub ch_offsets: [u16; 4],
}

/// Complete discovery result for a 4-byte-record PSG+DMA ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionDmaPsgDiscovery {
    pub data_segment: u16,
    pub pitch_segment: u16,
    pub segment_file_offset: usize,
    pub song_table_offset: u16,
    pub inst_table_offset: u16,
    pub wave_table_offset: u16,
    pub pitch_table: [u16; PITCH_TABLE_LEN],
    pub tracks: Vec<ActionDmaTrack>,
}

impl ActionDmaPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        for (idx, t) in self.tracks.iter().enumerate() {
            out.push(DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: t.header_offset,
                first_track: t.index as u16,
                track_count: 4,
                channels: vec![0, 1, 2, 3],
                estimated_seconds: 30.0f32,
                kind: "bgm".to_owned(),
            });
        }
        out
    }
}

/// True when a channel stream hits `0xFF` before playing any non-zero note.
fn is_channel_silent_stub(seg: &[u8], start_off: u16) -> bool {
    let mut pc = usize::from(start_off);
    for _ in 0..32 {
        let Some(&b0) = seg.get(pc) else {
            return true;
        };
        if b0 == 0xff {
            return true;
        }
        if b0 < 0x80 {
            let vol = seg.get(pc.saturating_add(3)).copied().unwrap_or(0);
            if b0 != 0 && vol != 0 {
                return false;
            }
            pc = pc.saturating_add(4);
            continue;
        }
        match b0 {
            0x80 | 0x81 | 0x82 | 0x84 | 0x85 | 0x86 | 0x88 | 0x89 | 0x8a | 0x8c | 0x90 => {
                pc = pc.saturating_add(2);
            }
            0x92 => pc = pc.saturating_add(4),
            _ => pc = pc.saturating_add(1),
        }
    }
    false
}

/// Auto-detect a 4-byte-record PSG+DMA driver and enumerate its tracks.
pub fn discover_action_dma_psg(rom: &[u8]) -> Result<ActionDmaPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for 4-byte-record PSG+DMA driver".into(),
        ));
    }

    let mut scan = 0usize;
    while scan + VOL_ATTEN_SIG.len() <= rom.len() {
        let Some(rel) = find_subslice(&rom[scan..], &VOL_ATTEN_SIG) else {
            break;
        };
        let sig_pos = scan + rel;
        scan = sig_pos + 1;

        // 1. Locate `song_table_offset` before `sig_pos`.
        let st_start = sig_pos.saturating_sub(0x220);
        let Some(st_rel) = find_subslice(&rom[st_start..sig_pos], &SONG_TBL_PREFIX) else {
            continue;
        };
        let st_pos = st_start + st_rel;
        if st_pos + 9 > rom.len() || rom[st_pos + 7..st_pos + 9] != [0x8b, 0x37] {
            continue;
        }
        let song_table_offset = u16::from_le_bytes([rom[st_pos + 5], rom[st_pos + 6]]);

        // 2. Locate `data_segment` (DS) and `pitch_segment` (ES).
        let ds_start = sig_pos.saturating_sub(0x180);
        let ds_end = sig_pos.saturating_sub(0x40);
        if ds_end <= ds_start + 10 {
            continue;
        }
        let ds_win = &rom[ds_start..ds_end];
        let mut segs: Option<(u16, u16)> = None;
        for i in 0..ds_win.len().saturating_sub(10) {
            if ds_win[i] == 0xb8
                && ds_win[i + 3..i + 6] == [0x8e, 0xd8, 0xb8]
                && ds_win[i + 8..i + 10] == [0x8e, 0xc0]
            {
                let dseg = u16::from_le_bytes([ds_win[i + 1], ds_win[i + 2]]);
                let pseg = u16::from_le_bytes([ds_win[i + 6], ds_win[i + 7]]);
                segs = Some((dseg, pseg));
                break;
            }
        }
        let Some((data_segment, pitch_segment)) = segs else {
            continue;
        };
        let Some(seg_file_off) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let Some(pitch_seg_off) = linear_seg_to_file_offset(rom.len(), pitch_segment) else {
            continue;
        };

        // 3. Locate `pitch_offset` in `05de` (`bf <pitch_off:u16> d1 e3 26 8b 01`).
        let p_start = sig_pos.saturating_add(0x150).min(rom.len());
        let p_end = sig_pos.saturating_add(0x300).min(rom.len());
        let mut pitch_offset = 0u16;
        if p_end > p_start + 8 {
            if let Some(p_rel) = find_subslice(&rom[p_start..p_end], &PITCH_LOOKUP_TAIL) {
                let abs = p_start + p_rel;
                if abs >= 3 && rom[abs - 3] == 0xbf {
                    pitch_offset = u16::from_le_bytes([rom[abs - 2], rom[abs - 1]]);
                }
            }
        }

        // 4. Locate `inst_table_offset` and `wave_table_offset`.
        let iw_end = sig_pos.saturating_add(0x400).min(rom.len());
        let Some(iw_rel) = find_subslice(&rom[sig_pos..iw_end], &INST_WAVE_PREFIX) else {
            continue;
        };
        let iw_pos = sig_pos + iw_rel;
        if iw_pos + 0x18 > rom.len() || rom[iw_pos + 0x15] != 0xbe {
            continue;
        }
        let inst_table_offset = u16::from_le_bytes([rom[iw_pos + 5], rom[iw_pos + 6]]);
        let wave_table_offset = u16::from_le_bytes([rom[iw_pos + 0x16], rom[iw_pos + 0x17]]);

        // 5. Read and validate pitch table.
        let p_base = pitch_seg_off.saturating_add(usize::from(pitch_offset));
        if p_base.saturating_add(PITCH_TABLE_LEN * 2) > rom.len() {
            continue;
        }
        let mut pitch_table = [0xffffu16; PITCH_TABLE_LEN];
        let mut valid_pitches = 0usize;
        for (i, slot) in pitch_table.iter_mut().enumerate() {
            let v = u16::from_le_bytes([rom[p_base + i * 2], rom[p_base + i * 2 + 1]]);
            *slot = v;
            if v > 0 && v <= 0x07ff {
                valid_pitches += 1;
            }
        }
        if valid_pitches < 24 {
            continue;
        }

        // 6. Enumerate song table at `data_segment:song_table_offset`.
        let seg_end = seg_file_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_file_off..seg_end];
        let Some(first_hdr) = read_u16_le(seg, usize::from(song_table_offset)) else {
            continue;
        };
        let max_entries = if first_hdr > song_table_offset {
            usize::from((first_hdr - song_table_offset) / 2).min(MAX_SONGS)
        } else {
            MAX_SONGS
        };

        let mut tracks = Vec::new();
        for idx in 0..max_entries {
            let Some(hdr_off) = read_u16_le(seg, usize::from(song_table_offset) + idx * 2) else {
                break;
            };
            if hdr_off == 0 || hdr_off == 0xffff {
                break;
            }
            let hpos = usize::from(hdr_off);
            if hpos.saturating_add(8) > seg.len() {
                break;
            }
            let mut ch_offsets = [0u16; 4];
            let mut ok = true;
            for (c, slot) in ch_offsets.iter_mut().enumerate() {
                let rel_off = read_u16_le(seg, hpos + c * 2).unwrap_or(0xffff);
                if rel_off >= 0x8000 {
                    ok = false;
                    break;
                }
                let abs_off = hdr_off.wrapping_add(rel_off);
                if usize::from(abs_off) >= seg.len() {
                    ok = false;
                    break;
                }
                *slot = abs_off;
            }
            if !ok {
                break;
            }
            if ch_offsets
                .iter()
                .all(|&off| is_channel_silent_stub(seg, off))
            {
                continue;
            }
            tracks.push(ActionDmaTrack {
                index: idx,
                header_offset: seg_file_off.saturating_add(hpos),
                ch_offsets,
            });
        }

        if !tracks.is_empty() {
            return Ok(ActionDmaPsgDiscovery {
                data_segment,
                pitch_segment,
                segment_file_offset: seg_file_off,
                song_table_offset,
                inst_table_offset,
                wave_table_offset,
                pitch_table,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "4-byte-record PSG+DMA driver not found".into(),
    ))
}

#[derive(Clone)]
struct ChannelState {
    active: bool,
    hw_ch: u8,
    pc: u16,
    note: u8,
    duration: u16,
    gate: u8,
    cur_vol: u8,
    vol_atten: u8,
    inst_release: u8,
    decay_rate: u8,
    decay_timer: u8,
    vib_speed: u8,
    vib_delay: u8,
    vib_cnt: u8,
    vib_dly_cnt: u8,
    vib_delta: i16,
    loop_stack: [(u16, u8); MAX_LOOP_DEPTH],
    loop_depth: usize,
}

impl ChannelState {
    fn new(hw_ch: u8, pc: u16) -> Self {
        Self {
            active: true,
            hw_ch,
            pc,
            note: 0,
            duration: 1,
            gate: 0,
            cur_vol: 0,
            vol_atten: 0,
            inst_release: 0,
            decay_rate: 0,
            decay_timer: 0,
            vib_speed: 0,
            vib_delay: 0,
            vib_cnt: 0,
            vib_dly_cnt: 0,
            vib_delta: 0,
            loop_stack: [(0, 0); MAX_LOOP_DEPTH],
            loop_depth: 0,
        }
    }

    fn load_instrument(
        &mut self,
        seg: &[u8],
        disc: &ActionDmaPsgDiscovery,
        inst_idx: u8,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        let entry_off = usize::from(disc.inst_table_offset)
            .saturating_add(usize::from(inst_idx).saturating_mul(4));
        let wave_idx = read_u16_le(seg, entry_off).unwrap_or(0);
        self.inst_release = seg.get(entry_off.saturating_add(3)).copied().unwrap_or(0);
        let wave_off = usize::from(disc.wave_table_offset)
            .saturating_add(usize::from(wave_idx).saturating_mul(16));
        let wave = seg
            .get(wave_off..wave_off.saturating_add(16))
            .and_then(|s| <[u8; 16]>::try_from(s).ok())
            .unwrap_or(DEFAULT_SQUARE_WAVE);
        sink.load_wave(cycle, self.hw_ch, &wave);
    }

    fn step_decay(&mut self, sink: &mut PsgEventSink, cycle: u64) {
        if self.decay_rate == 0 {
            return;
        }
        if self.decay_timer == 0 {
            self.decay_timer = self.decay_rate;
            let hi = (self.cur_vol >> 4).saturating_sub(1);
            let lo = (self.cur_vol & 0x0f).saturating_sub(1);
            self.cur_vol = (hi << 4) | lo;
            if self.cur_vol == 0 {
                self.decay_rate = 0;
            }
            sink.write_port(cycle, 0x88 + self.hw_ch, self.cur_vol);
            if self.hw_ch == 3 && self.cur_vol != 0 {
                sink.write_port(cycle, 0x8e, (self.note & 0x1f) | 0x18);
            }
        }
        self.decay_timer = self.decay_timer.saturating_sub(1);
    }

    fn step_vibrato(
        &mut self,
        pitch_table: &[u16; PITCH_TABLE_LEN],
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        if self.vib_speed == 0 || self.hw_ch == 3 || self.note == 0 {
            return;
        }
        if self.vib_dly_cnt > 0 {
            self.vib_dly_cnt -= 1;
            return;
        }
        if self.vib_cnt == 0 {
            self.vib_cnt = self.vib_speed;
            let base = pitch_table
                .get(usize::from(self.note))
                .copied()
                .unwrap_or(0xffff);
            if base != 0xffff {
                let p = base.wrapping_add(self.vib_delta as u16) & 0x07ff;
                sink.write_pitch(cycle, self.hw_ch, p);
                self.vib_delta = self.vib_delta.wrapping_neg();
            }
        }
        self.vib_cnt = self.vib_cnt.saturating_sub(1);
    }

    fn fetch_next(
        &mut self,
        seg: &[u8],
        disc: &ActionDmaPsgDiscovery,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        let mut ops = 0usize;
        while ops < MAX_OPCODES_PER_TICK && self.active {
            ops += 1;
            let Some(&b0) = seg.get(usize::from(self.pc)) else {
                self.active = false;
                sink.write_port(cycle, 0x88 + self.hw_ch, 0);
                return;
            };
            self.pc = self.pc.wrapping_add(1);

            if b0 == 0xff {
                self.active = false;
                self.cur_vol = 0;
                self.decay_rate = 0;
                sink.write_port(cycle, 0x88 + self.hw_ch, 0);
                return;
            }

            if b0 < 0x80 {
                let dur = seg.get(usize::from(self.pc)).copied().unwrap_or(1);
                let gate = seg
                    .get(usize::from(self.pc.wrapping_add(1)))
                    .copied()
                    .unwrap_or(0);
                let raw_vol = seg
                    .get(usize::from(self.pc.wrapping_add(2)))
                    .copied()
                    .unwrap_or(0);
                self.pc = self.pc.wrapping_add(3);

                if b0 == 0 {
                    self.note = 0;
                    self.cur_vol = 0;
                    self.decay_rate = 0;
                    sink.write_port(cycle, 0x88 + self.hw_ch, 0);
                    self.duration = u16::from(dur).max(1);
                    return;
                }

                self.note = b0;
                self.duration = u16::from(dur).max(1);
                self.gate = gate;
                self.decay_rate = 0;
                self.decay_timer = 0;
                self.vib_cnt = self.vib_speed;
                self.vib_dly_cnt = self.vib_delay;

                let hi = (raw_vol >> 4).saturating_sub(self.vol_atten >> 4);
                let lo = (raw_vol & 0x0f).saturating_sub(self.vol_atten & 0x0f);
                self.cur_vol = (hi << 4) | lo;

                if self.hw_ch == 3 {
                    sink.write_port(cycle, 0x88 + self.hw_ch, self.cur_vol);
                    sink.write_port(cycle, 0x8e, (b0 & 0x1f) | 0x18);
                } else {
                    let period = disc
                        .pitch_table
                        .get(usize::from(b0))
                        .copied()
                        .unwrap_or(0xffff);
                    if period != 0xffff {
                        sink.write_port(cycle, 0x88 + self.hw_ch, self.cur_vol);
                        sink.write_pitch(cycle, self.hw_ch, period);
                    }
                }
                return;
            }

            match b0 {
                0x80 => {
                    let inst = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                    self.load_instrument(seg, disc, inst, sink, cycle);
                }
                0x81 | 0x82 => {
                    self.pc = self.pc.wrapping_add(1);
                }
                0x84 => {
                    self.vol_atten = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                }
                0x85 => {
                    let time = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                    sink.write_port(cycle, 0x8d, time);
                }
                0x86 => {
                    let step = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                    sink.write_port(cycle, 0x8c, step);
                    let next = sink.snd_ctrl | 0x40;
                    sink.write_port(cycle, 0x90, next);
                }
                0x87 => {
                    let next = sink.snd_ctrl & !0x40;
                    sink.write_port(cycle, 0x90, next);
                }
                0x88 => {
                    let spd = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                    self.vib_speed = spd;
                    self.vib_cnt = spd;
                }
                0x89 => {
                    self.pc = self.pc.wrapping_add(1);
                    self.vib_delta = 1;
                }
                0x8a => {
                    self.vib_delay = seg.get(usize::from(self.pc)).copied().unwrap_or(0);
                    self.pc = self.pc.wrapping_add(1);
                }
                0x8b => {
                    self.vib_speed = 0;
                    self.vib_cnt = 0;
                }
                0x8c => {
                    self.pc = self.pc.wrapping_add(1);
                }
                0x90 => {
                    let cnt = seg.get(usize::from(self.pc)).copied().unwrap_or(1);
                    self.pc = self.pc.wrapping_add(1);
                    if self.loop_depth < MAX_LOOP_DEPTH {
                        self.loop_stack[self.loop_depth] = (self.pc, cnt.max(1));
                        self.loop_depth += 1;
                    }
                }
                0x91 => {
                    if self.loop_depth > 0 {
                        let top = &mut self.loop_stack[self.loop_depth - 1];
                        top.1 = top.1.saturating_sub(1);
                        if top.1 == 0 {
                            self.loop_depth -= 1;
                        } else {
                            self.pc = top.0;
                        }
                    }
                }
                0x92 => {
                    self.pc = self.pc.wrapping_add(3);
                }
                _ => {}
            }
        }
        self.duration = 1;
    }
}

/// Synthesize a discovered 4-byte-record PSG+DMA track to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_action_dma_psg_track_wav(
    rom: &[u8],
    disc: &ActionDmaPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let seg_end = disc
        .segment_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seg = rom
        .get(disc.segment_file_offset..seg_end)
        .ok_or_else(|| Error::Malformed("4-byte-record PSG+DMA segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x8f, 0x0b);
    sink.write_port(0, 0x8e, 0x1f);
    sink.write_port(0, 0x90, 0x8f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
    }
    sink.push_waves(0);

    let mut channels = [
        ChannelState::new(0, track.ch_offsets[0]),
        ChannelState::new(1, track.ch_offsets[1]),
        ChannelState::new(2, track.ch_offsets[2]),
        ChannelState::new(3, track.ch_offsets[3]),
    ];
    for ch in &mut channels {
        ch.load_instrument(seg, disc, 1, &mut sink, 0);
    }

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);

        for ch in &mut channels {
            if !ch.active {
                continue;
            }
            ch.step_decay(&mut sink, cycle);

            if ch.gate == 0 {
                if ch.hw_ch == 3 {
                    if ch.cur_vol != 0 {
                        ch.cur_vol = 0;
                        sink.write_port(cycle, 0x88 + ch.hw_ch, 0);
                    }
                    ch.decay_rate = 0;
                } else if ch.decay_rate == 0 && ch.inst_release != 0 {
                    ch.decay_rate = ch.inst_release;
                    ch.decay_timer = ch.inst_release;
                }
            } else {
                ch.gate -= 1;
            }

            ch.step_vibrato(&disc.pitch_table, &mut sink, cycle);

            if ch.duration > 0 {
                ch.duration -= 1;
            }
            if ch.duration == 0 {
                ch.fetch_next(seg, disc, &mut sink, cycle);
            }
        }

        simulated_ticks = tick + 1;
        if channels.iter().all(|c| !c.active) {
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

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let seg: u16 = 0xf000;
        let seg_off = linear_seg_to_file_offset(rom.len(), seg).unwrap();

        let code = 0x1000usize;
        // Song table prefix at code + 0x00.
        let song_tbl: u16 = 0x0200;
        rom[code..code + 5].copy_from_slice(&SONG_TBL_PREFIX);
        rom[code + 5..code + 7].copy_from_slice(&song_tbl.to_le_bytes());
        rom[code + 7..code + 9].copy_from_slice(&[0x8b, 0x37]);

        // DS/ES load at code + 0x50.
        let ds_pos = code + 0x50;
        rom[ds_pos..ds_pos + 10].copy_from_slice(&[
            0xb8,
            seg as u8,
            (seg >> 8) as u8,
            0x8e,
            0xd8,
            0xb8,
            seg as u8,
            (seg >> 8) as u8,
            0x8e,
            0xc0,
        ]);

        // VOL_ATTEN_SIG at code + 0x140.
        let sig_pos = code + 0x140;
        rom[sig_pos..sig_pos + VOL_ATTEN_SIG.len()].copy_from_slice(&VOL_ATTEN_SIG);

        // Pitch lookup at sig_pos + 0x180.
        let pl = sig_pos + 0x180;
        rom[pl..pl + 3].copy_from_slice(&[0xbf, 0x00, 0x00]);
        rom[pl + 3..pl + 8].copy_from_slice(&PITCH_LOOKUP_TAIL);

        // Inst & wave table load at sig_pos + 0x200.
        let iw = sig_pos + 0x200;
        let inst_tbl: u16 = 0x0400;
        let wave_tbl: u16 = 0x0440;
        rom[iw..iw + 5].copy_from_slice(&INST_WAVE_PREFIX);
        rom[iw + 5..iw + 7].copy_from_slice(&inst_tbl.to_le_bytes());
        rom[iw + 0x15] = 0xbe;
        rom[iw + 0x16..iw + 0x18].copy_from_slice(&wave_tbl.to_le_bytes());

        // Pitch table at seg_off + 0x0000 (128 words).
        for i in 0..PITCH_TABLE_LEN {
            let p = if i < 24 {
                0xffffu16
            } else {
                (0x0400u16 + (i as u16) * 4).min(0x07f0)
            };
            rom[seg_off + i * 2..seg_off + i * 2 + 2].copy_from_slice(&p.to_le_bytes());
        }

        // Inst 0 & 1 at 0x0400, wave 0 at 0x0440.
        rom[seg_off + 0x400..seg_off + 0x408].copy_from_slice(&[0, 0, 1, 2, 0, 0, 1, 2]);
        rom[seg_off + 0x440..seg_off + 0x450].copy_from_slice(&DEFAULT_SQUARE_WAVE);

        // Song 0 pointer at 0x0200 -> header at 0x0210.
        rom[seg_off + 0x200..seg_off + 0x202].copy_from_slice(&0x0210u16.to_le_bytes());
        // Header at 0x0210: 4 relative channel offsets.
        rom[seg_off + 0x210..seg_off + 0x218]
            .copy_from_slice(&[0x08, 0x00, 0x20, 0x00, 0x20, 0x00, 0x20, 0x00]);
        // Ch0 stream at 0x0218: inst 1, 3 notes, end.
        let ch0: [u8; 15] = [
            0x80, 0x01, 0x30, 0x10, 0x0c, 0xff, 0x34, 0x10, 0x0c, 0xff, 0x37, 0x10, 0x0c, 0xff,
            0xff,
        ];
        rom[seg_off + 0x218..seg_off + 0x218 + ch0.len()].copy_from_slice(&ch0);
        // Silent ch1..3 at 0x0230: 0xFF.
        rom[seg_off + 0x230] = 0xff;
        rom
    }

    #[test]
    fn discover_and_render_synthetic_action_dma_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_action_dma_psg(&rom).expect("discover synthetic action-dma-psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_action_dma_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
        assert!(wav.len() > 44);
        let (samples, _) = wav[44..].as_chunks::<2>();
        let peak = samples
            .iter()
            .map(|&b| i16::from_le_bytes(b).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 100, "expected audible WAV, peak={peak}");
    }
}
