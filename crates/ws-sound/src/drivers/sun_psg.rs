//! 4-channel ADSR byte-stream PSG driver (`ws.sound.tri-psg`).
//!
//! Architecture:
//! - 8 virtual sequence slots (4 SFX slots `0..3`, 4 BGM slots `4..7`) mapped
//!   onto the 4 WonderSwan PSG channels, ticked at VBlank (75 Hz, 40,704 cycles).
//! - All tables (96-word 11-bit period table, waveform pointer table, song
//!   pointer table, and sequence streams) reside in a single linear ROM segment.
//! - Each song header begins with `(ch_mask: u8, priority: u8)` followed by one
//!   `u16` stream offset per set bit in `ch_mask` (MSB to LSB).
//! - Stream bytes `< 0xC0` encode `(semitone << 4) | len_nibble`; `0xC0..0xDF`
//!   encode rests; `0xE0..0xFF` encode octave, volume, ADSR, pan, waveform,
//!   Ch3 sweep, Ch4 LFSR noise, tempo scale, subroutines, nested loops, and end.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
    DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Distinctive 13-byte opcode-interpreter entry prefix:
/// `mov ah, es:[bp]; mov al, ah; sub al, 0xe0; jae +0x62; cmp ah, 0xc0`.
const INTERP_SIG: [u8; 13] = [
    0x26, 0x8a, 0x66, 0x00, 0x8a, 0xc4, 0x2c, 0xe0, 0x73, 0x62, 0x80, 0xfc, 0xc0,
];

/// Pitch-table load suffix following `mov si, data_seg; mov es, si; mov di, pitch_off`:
/// `add di, cx; mov cx, es:[di]`.
const PITCH_LOAD_TAIL: [u8; 5] = [0x03, 0xf9, 0x26, 0x8b, 0x0d];

/// Song-table launcher tail following `mov dx, data_seg; mov es, dx; mov bx, song_tbl`:
/// `pop dx; shr dx, 8; mov di, dx; add di, di; add bx, di; mov bp, es:[bx]`.
const SONG_TBL_TAIL: [u8; 13] = [
    0x5a, 0xc1, 0xea, 0x08, 0x8b, 0xfa, 0x03, 0xff, 0x03, 0xdf, 0x26, 0x8b, 0x2f,
];

/// Wave-table load tail following `mov dx, data_seg; mov ds, dx; mov bx, wave_tbl`:
/// `add bx, ax; mov bx, [bx]`.
const WAVE_TBL_TAIL: [u8; 4] = [0x03, 0xd8, 0x8b, 0x1f];

/// Total 16-bit entries in the 8-octave × 12-semitone period table.
const PITCH_TABLE_LEN: usize = 96;
/// Maximum wave-table pointers scanned.
const MAX_WAVES: usize = 32;
/// Maximum song-table entries scanned.
const MAX_SONGS: usize = 256;
/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_OPCODES_PER_TICK: usize = 256;
/// Brief silence tail appended after all channels finish.
const SILENCE_TAIL_TICKS: usize = 15;

/// One discovered song or sound-effect entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SunPsgTrack {
    pub index: usize,
    pub is_bgm: bool,
    pub ch_mask: u8,
    pub header_offset: usize,
    /// Active hardware channels `(hw_ch 0..3, stream_offset)`.
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for a 4-channel ADSR byte-stream PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SunPsgDiscovery {
    pub data_segment: u16,
    pub segment_file_offset: usize,
    pub pitch_offset: u16,
    pub song_table_offset: u16,
    pub wave_table_offset: u16,
    pub pitch_table: [u16; PITCH_TABLE_LEN],
    pub wave_offsets: Vec<u16>,
    pub tracks: Vec<SunPsgTrack>,
}

impl SunPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let mut chs: Vec<u8> = t.channels.iter().map(|&(c, _)| c).collect();
            chs.sort_unstable();
            chs.dedup();
            let track_count = chs.len().max(1) as u16;
            let (kind, name, estimated_seconds) = if t.is_bgm {
                bgm_num += 1;
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
            } else {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
            };
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: t.header_offset,
                first_track: t.index as u16,
                track_count,
                channels: chs,
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

/// True when a sequence stream terminates (`0xFF`) within its initial setup
/// bytes without playing any note (`< 0xC0`) or calling a subroutine (`0xF7`).
fn is_immediate_stop_stub(seg: &[u8], start_off: u16) -> bool {
    let mut pc = usize::from(start_off);
    for _ in 0..32 {
        let Some(&op) = seg.get(pc) else {
            return true;
        };
        if op < 0xc0 {
            return false;
        }
        if op < 0xe0 {
            pc = pc.saturating_add(1);
            continue;
        }
        match op {
            0xff => return true,
            0xf7 => return false,
            0xe0..=0xe7 | 0xf5 | 0xf9 | 0xfa | 0xfb | 0xfc => pc = pc.saturating_add(1),
            0xe8 | 0xe9 | 0xeb | 0xec | 0xed | 0xef | 0xf0..=0xf4 | 0xf6 | 0xfd | 0xfe => {
                pc = pc.saturating_add(2);
            }
            0xea | 0xf8 => pc = pc.saturating_add(3),
            0xee => pc = pc.saturating_add(4),
            _ => pc = pc.saturating_add(1),
        }
    }
    false
}

/// Search `rom[start..end]` for the song pointer table load using `data_seg`.
fn find_song_table(rom: &[u8], start: usize, end: usize, data_seg: u16) -> Option<u16> {
    let seg_bytes = data_seg.to_le_bytes();
    let end = end.min(rom.len());
    if end <= start + 21 {
        return None;
    }
    let slice = &rom[start..end];
    let mut scan = 0usize;
    while scan + 21 <= slice.len() {
        let Some(rel) = find_subslice(&slice[scan..], &SONG_TBL_TAIL) else {
            break;
        };
        let tail_pos = scan + rel;
        if tail_pos >= 8 {
            let hdr = &slice[tail_pos - 8..tail_pos];
            if hdr[0] == 0xba
                && hdr[1] == seg_bytes[0]
                && hdr[2] == seg_bytes[1]
                && hdr[3] == 0x8e
                && hdr[4] == 0xc2
                && hdr[5] == 0xbb
            {
                return Some(u16::from_le_bytes([hdr[6], hdr[7]]));
            }
        }
        scan = tail_pos + 1;
    }
    None
}

/// Search `rom[start..end]` for the wave pointer table load using `data_seg`.
fn find_wave_table(rom: &[u8], start: usize, end: usize, data_seg: u16) -> Option<u16> {
    let seg_bytes = data_seg.to_le_bytes();
    let end = end.min(rom.len());
    if end <= start + 12 {
        return None;
    }
    let slice = &rom[start..end];
    let mut scan = 0usize;
    while scan + 12 <= slice.len() {
        let Some(rel) = find_subslice(&slice[scan..], &WAVE_TBL_TAIL) else {
            break;
        };
        let tail_pos = scan + rel;
        if tail_pos >= 8 {
            let hdr = &slice[tail_pos - 8..tail_pos];
            if hdr[0] == 0xba
                && hdr[1] == seg_bytes[0]
                && hdr[2] == seg_bytes[1]
                && hdr[3] == 0x8e
                && hdr[4] == 0xda
                && hdr[5] == 0xbb
            {
                return Some(u16::from_le_bytes([hdr[6], hdr[7]]));
            }
        }
        scan = tail_pos + 1;
    }
    None
}

/// Auto-detect a 4-channel ADSR byte-stream PSG driver and enumerate its tracks.
pub fn discover_sun_psg(rom: &[u8]) -> Result<SunPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for ADSR byte-stream PSG driver".into(),
        ));
    }

    let mut scan = 0usize;
    while scan + INTERP_SIG.len() + 0x35 <= rom.len() {
        let Some(rel) = find_subslice(&rom[scan..], &INTERP_SIG) else {
            break;
        };
        let sig_pos = scan + rel;
        scan = sig_pos + 1;

        let p = sig_pos + 0x24;
        if p + 13 > rom.len() {
            continue;
        }
        if rom[p] != 0xbe
            || rom[p + 3..p + 6] != [0x8e, 0xc6, 0xbf]
            || rom[p + 8..p + 13] != PITCH_LOAD_TAIL
        {
            continue;
        }
        let data_segment = u16::from_le_bytes([rom[p + 1], rom[p + 2]]);
        let pitch_offset = u16::from_le_bytes([rom[p + 6], rom[p + 7]]);
        let Some(seg_file_off) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let seg_end = seg_file_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_file_off..seg_end];

        if usize::from(pitch_offset).saturating_add(PITCH_TABLE_LEN * 2) > seg.len() {
            continue;
        }
        let mut pitch_table = [0u16; PITCH_TABLE_LEN];
        let mut valid_pitches = 0usize;
        for (i, slot) in pitch_table.iter_mut().enumerate() {
            let val = read_u16_le(seg, usize::from(pitch_offset) + i * 2).unwrap_or(0);
            if val > 0 && val <= 0x07ff {
                *slot = val;
                valid_pitches += 1;
            }
        }
        if valid_pitches < 84 {
            continue;
        }

        let Some(song_table_offset) =
            find_song_table(rom, sig_pos.saturating_sub(0x600), sig_pos, data_segment)
        else {
            continue;
        };
        let Some(wave_table_offset) = find_wave_table(
            rom,
            sig_pos.saturating_sub(0x500),
            sig_pos.saturating_add(0x500),
            data_segment,
        ) else {
            continue;
        };

        // Parse waveform pointer table.
        let mut wave_offsets = Vec::new();
        for i in 0..MAX_WAVES {
            let Some(w_off) = read_u16_le(seg, usize::from(wave_table_offset) + i * 2) else {
                break;
            };
            if w_off == 0xffff || usize::from(w_off).saturating_add(16) > seg.len() {
                break;
            }
            wave_offsets.push(w_off);
        }

        // Determine upper bound of song pointer table inside `seg`.
        let mut table_end = seg.len();
        if usize::from(pitch_offset) > usize::from(song_table_offset) {
            table_end = table_end.min(usize::from(pitch_offset));
        }
        if usize::from(wave_table_offset) > usize::from(song_table_offset) {
            table_end = table_end.min(usize::from(wave_table_offset));
        }

        let mut seen_ptrs: Vec<u16> = Vec::new();
        let mut bgm_tracks = Vec::new();
        let mut sfx_tracks = Vec::new();

        for idx in 0..MAX_SONGS {
            let entry_pos = usize::from(song_table_offset).saturating_add(idx * 2);
            if entry_pos + 2 > table_end {
                break;
            }
            let Some(hdr_ptr) = read_u16_le(seg, entry_pos) else {
                break;
            };
            if hdr_ptr == 0xffff {
                break;
            }
            let hdr_pos = usize::from(hdr_ptr);
            if hdr_pos.saturating_add(4) > seg.len() {
                break;
            }
            let ch_mask = seg[hdr_pos];
            let nch = ch_mask.count_ones() as usize;
            if ch_mask == 0 || nch > 8 || hdr_pos.saturating_add(2 + nch * 2) > seg.len() {
                break;
            }

            // Tighten table_end whenever a valid header sits after song_table_offset.
            if hdr_pos > usize::from(song_table_offset) && hdr_pos < table_end {
                table_end = hdr_pos;
            }

            if seen_ptrs.contains(&hdr_ptr) {
                continue;
            }

            let mut channels = Vec::with_capacity(nch);
            let mut stream_idx = 0usize;
            let mut valid = true;
            for bit in (0..8u8).rev() {
                if (ch_mask & (1 << bit)) != 0 {
                    let Some(s_off) = read_u16_le(seg, hdr_pos + 2 + stream_idx * 2) else {
                        valid = false;
                        break;
                    };
                    if usize::from(s_off) >= seg.len() {
                        valid = false;
                        break;
                    }
                    // Virtual slots 7..4 (SFX) and 3..0 (BGM) map onto HW channels 3..0.
                    let hw_ch = bit & 3;
                    channels.push((hw_ch, s_off));
                    stream_idx += 1;
                }
            }
            if !valid || channels.is_empty() {
                continue;
            }
            if channels
                .iter()
                .all(|&(_, s_off)| is_immediate_stop_stub(seg, s_off))
            {
                continue;
            }

            seen_ptrs.push(hdr_ptr);
            let is_bgm = (ch_mask & 0x0f) != 0;
            let track = SunPsgTrack {
                index: idx,
                is_bgm,
                ch_mask,
                header_offset: seg_file_off.saturating_add(hdr_pos),
                channels,
            };
            if is_bgm {
                bgm_tracks.push(track);
            } else {
                sfx_tracks.push(track);
            }
        }

        bgm_tracks.extend(sfx_tracks);
        if !bgm_tracks.is_empty() {
            return Ok(SunPsgDiscovery {
                data_segment,
                segment_file_offset: seg_file_off,
                pitch_offset,
                song_table_offset,
                wave_table_offset,
                pitch_table,
                wave_offsets,
                tracks: bgm_tracks,
            });
        }
    }

    Err(Error::Malformed(
        "ADSR byte-stream PSG driver not found".into(),
    ))
}

#[derive(Clone)]
struct ChannelState {
    active: bool,
    hw_ch: u8,
    pc: u16,
    sub_ret: Option<u16>,
    loop1_pc: u16,
    loop1_cnt: u8,
    loop2_pc: u16,
    loop2_cnt: u8,
    timer: u16,
    tempo_scale: u8,
    octave_idx: u8,
    pitch: u16,
    key_state: u8,
    prev_key: u8,
    env_phase: u8,
    env_timer: u8,
    env_vol: u8,
    peak_and_floor: u8,
    attack_param: u8,
    decay_param: u8,
    release_param: u8,
    pan: u8,
    wave_idx: u8,
    noise_mode: u8,
    is_noise: bool,
    is_sweep: bool,
    last_wave: u8,
    last_pitch: u16,
}

impl ChannelState {
    fn new(hw_ch: u8, start_pc: u16) -> Self {
        Self {
            active: true,
            hw_ch,
            pc: start_pc,
            sub_ret: None,
            loop1_pc: start_pc,
            loop1_cnt: 0xff,
            loop2_pc: start_pc,
            loop2_cnt: 0xff,
            timer: 1,
            tempo_scale: 1,
            octave_idx: 0,
            pitch: 0,
            key_state: 0,
            prev_key: 0,
            env_phase: 0,
            env_timer: 1,
            env_vol: 0,
            peak_and_floor: 0xf0,
            attack_param: 0x0f,
            decay_param: 0x0f,
            release_param: 0x00,
            pan: 0xff,
            wave_idx: 1,
            noise_mode: 0,
            is_noise: false,
            is_sweep: false,
            last_wave: 0xff,
            last_pitch: 0xffff,
        }
    }

    fn fetch_step(
        &mut self,
        seg: &[u8],
        pitch_table: &[u16; PITCH_TABLE_LEN],
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        let mut ops = 0usize;
        while ops < MAX_OPCODES_PER_TICK {
            ops += 1;
            let Some(&op) = seg.get(usize::from(self.pc)) else {
                self.key_state = 1;
                self.active = false;
                return;
            };
            if op < 0xc0 {
                let semi = usize::from(op >> 4);
                let idx = usize::from(self.octave_idx).saturating_add(semi);
                self.pitch = pitch_table.get(idx).copied().unwrap_or(0);
                self.key_state = 0xff;
                self.env_phase = 0;
                self.env_timer = 1;
                self.pc = self.pc.wrapping_add(1);
                let len = u16::from(op & 0x0f).saturating_mul(u16::from(self.tempo_scale.max(1)));
                self.timer = len.max(1);
                return;
            }
            if op < 0xe0 {
                self.pitch = 0;
                self.key_state = 0;
                self.pc = self.pc.wrapping_add(1);
                let len = u16::from(op & 0x0f).saturating_mul(u16::from(self.tempo_scale.max(1)));
                self.timer = len.max(1);
                return;
            }
            match op {
                0xe0..=0xe7 => {
                    self.octave_idx = (op & 0x07).saturating_mul(12);
                    self.pc = self.pc.wrapping_add(1);
                }
                0xe8 | 0xeb | 0xec | 0xef => {
                    self.pc = self.pc.wrapping_add(2);
                }
                0xe9 => {
                    self.peak_and_floor = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0xf0);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xea => {
                    let sw_time = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    let sw_step = seg
                        .get(usize::from(self.pc.wrapping_add(2)))
                        .copied()
                        .unwrap_or(0);
                    self.is_sweep = true;
                    sink.write_port(cycle, 0x8d, sw_time);
                    sink.write_port(cycle, 0x8c, sw_step);
                    self.pc = self.pc.wrapping_add(3);
                }
                0xed => {
                    self.wave_idx = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xee => {
                    self.pc = self.pc.wrapping_add(4);
                }
                0xf0 => {
                    self.attack_param = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf1 => {
                    self.decay_param = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf2 => {
                    self.release_param = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf3 => {
                    self.pan = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0xff);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf4 => {
                    let arg = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(0);
                    self.is_noise = true;
                    self.noise_mode = arg & 0x07;
                    sink.write_port(cycle, 0x8e, self.noise_mode | 0x18);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf5 | 0xfa => {
                    self.pc = self.pc.wrapping_add(1);
                }
                0xf6 => {
                    self.tempo_scale = seg
                        .get(usize::from(self.pc.wrapping_add(1)))
                        .copied()
                        .unwrap_or(1);
                    self.pc = self.pc.wrapping_add(2);
                }
                0xf7 => {
                    if let Some(target) = read_u16_le(seg, usize::from(self.pc.wrapping_add(1))) {
                        self.sub_ret = Some(self.pc.wrapping_add(3));
                        self.pc = target;
                    } else {
                        self.pc = self.pc.wrapping_add(3);
                    }
                }
                0xf8 => {
                    self.pc = self.pc.wrapping_add(3);
                }
                0xf9 => {
                    if let Some(ret) = self.sub_ret.take() {
                        self.pc = ret;
                    } else {
                        self.pc = self.pc.wrapping_add(1);
                    }
                }
                0xfb => {
                    self.pc = self.pc.wrapping_add(1);
                    self.loop1_pc = self.pc;
                }
                0xfc => {
                    self.pc = self.pc.wrapping_add(1);
                    self.loop2_pc = self.pc;
                }
                0xfd => {
                    if self.loop1_cnt == 0xff {
                        let cnt = seg
                            .get(usize::from(self.pc.wrapping_add(1)))
                            .copied()
                            .unwrap_or(1);
                        if cnt == 0x7f {
                            self.pc = self.loop1_pc;
                        } else if cnt <= 1 {
                            self.pc = self.pc.wrapping_add(2);
                        } else {
                            self.loop1_cnt = cnt - 1;
                            self.pc = self.loop1_pc;
                        }
                    } else {
                        self.loop1_cnt = self.loop1_cnt.saturating_sub(1);
                        if self.loop1_cnt == 0 {
                            self.loop1_cnt = 0xff;
                            self.pc = self.pc.wrapping_add(2);
                        } else {
                            self.pc = self.loop1_pc;
                        }
                    }
                }
                0xfe => {
                    if self.loop2_cnt == 0xff {
                        let cnt = seg
                            .get(usize::from(self.pc.wrapping_add(1)))
                            .copied()
                            .unwrap_or(1);
                        if cnt == 0x7f {
                            self.pc = self.loop2_pc;
                        } else if cnt <= 1 {
                            self.pc = self.pc.wrapping_add(2);
                        } else {
                            self.loop2_cnt = cnt - 1;
                            self.pc = self.loop2_pc;
                        }
                    } else {
                        self.loop2_cnt = self.loop2_cnt.saturating_sub(1);
                        if self.loop2_cnt == 0 {
                            self.loop2_cnt = 0xff;
                            self.pc = self.pc.wrapping_add(2);
                        } else {
                            self.pc = self.loop2_pc;
                        }
                    }
                }
                0xff => {
                    self.key_state = 1;
                    return;
                }
                _ => {
                    self.pc = self.pc.wrapping_add(1);
                }
            }
        }
        // Per-tick opcode cap hit: hold for 1 tick to prevent livelock.
        self.timer = 1;
    }

    fn step_adsr(&mut self) {
        if self.key_state == 1 && self.prev_key == 0 {
            self.active = false;
            self.env_vol = 0;
            return;
        }
        if self.key_state == 0 && self.prev_key == 0 {
            return;
        }
        let peak = self.peak_and_floor >> 4;
        let floor = self.peak_and_floor & 0x0f;
        let atk_rate = self.attack_param >> 4;
        let atk_start = self.attack_param & 0x0f;
        let dec_rate = self.decay_param >> 4;
        let sustain = self.decay_param & 0x0f;
        let rel_rate = self.release_param & 0x0f;

        match self.env_phase {
            0 => {
                self.prev_key = self.key_state;
                self.env_vol = atk_start;
                if atk_start < peak {
                    if atk_rate != 0 {
                        self.env_timer = atk_rate;
                        self.env_phase = 1;
                        return;
                    }
                    self.env_vol = peak;
                }
                // Enter decay.
                if sustain < self.env_vol {
                    if dec_rate != 0 {
                        self.env_timer = dec_rate;
                        self.env_phase = 3;
                        return;
                    }
                    self.env_vol = sustain;
                }
                self.env_phase = 4;
            }
            1 => {
                if self.env_timer == 0 {
                    self.env_vol = self.env_vol.saturating_add(1).min(15);
                    if self.env_vol >= peak {
                        self.env_vol = peak;
                        if sustain < self.env_vol && dec_rate != 0 {
                            self.env_timer = dec_rate;
                            self.env_phase = 3;
                        } else {
                            if sustain < self.env_vol {
                                self.env_vol = sustain;
                            }
                            self.env_phase = 4;
                        }
                    } else {
                        self.env_timer = atk_rate;
                    }
                } else {
                    self.env_timer -= 1;
                }
            }
            3 => {
                self.env_timer = self.env_timer.saturating_sub(1);
                if self.env_timer == 0 {
                    self.env_vol = self.env_vol.saturating_sub(1);
                    if self.env_vol <= sustain {
                        self.env_vol = sustain;
                        self.env_phase = 4;
                    } else {
                        self.env_timer = dec_rate;
                    }
                }
            }
            4 | 5 => {
                self.env_phase = 5;
                if self.key_state != self.prev_key {
                    if rel_rate == 0 {
                        self.env_vol = 0;
                        self.env_phase = 8;
                        if self.key_state == 1 {
                            self.active = false;
                        }
                    } else {
                        self.env_timer = rel_rate;
                        self.env_phase = 7;
                    }
                }
            }
            7 => {
                self.env_timer = self.env_timer.saturating_sub(1);
                if self.env_timer == 0 {
                    if self.env_vol <= floor {
                        self.env_vol = 0;
                        self.env_phase = 8;
                        if self.key_state == 1 {
                            self.active = false;
                        }
                    } else {
                        self.env_vol = self.env_vol.saturating_sub(1);
                        self.env_timer = rel_rate;
                    }
                }
            }
            _ => {
                if self.key_state == 1 {
                    self.active = false;
                }
                self.env_vol = 0;
            }
        }
    }
}

/// Synthesize a discovered track to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_sun_psg_track_wav(
    rom: &[u8],
    disc: &SunPsgDiscovery,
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
        .ok_or_else(|| Error::Malformed("ADSR byte-stream PSG segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x8f, 0x10);
    sink.write_port(0, 0x90, 0x0f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
    }
    sink.push_waves(0);

    let mut channels: Vec<ChannelState> = track
        .channels
        .iter()
        .map(|&(hw_ch, start_pc)| ChannelState::new(hw_ch, start_pc))
        .collect();

    let mut last_vol = [0xffu8; 4];
    let mut last_ctrl = 0x0fu8;
    let mut idle_ticks = 0usize;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);

        let mut any_active = false;
        let mut ctrl = 0x0fu8;
        for ch in &mut channels {
            if !ch.active {
                continue;
            }
            ch.timer = ch.timer.saturating_sub(1);
            if ch.timer == 0 {
                ch.fetch_step(seg, &disc.pitch_table, &mut sink, cycle);
            }
            ch.step_adsr();
            if ch.active {
                any_active = true;
            }
        }

        // Write hardware channel state.
        let mut hw_vol = [0u8; 4];
        for ch in &mut channels {
            let hc = usize::from(ch.hw_ch & 3);
            if ch.active && ch.pitch != 0 {
                if ch.last_wave != ch.wave_idx {
                    ch.last_wave = ch.wave_idx;
                    let wave = disc
                        .wave_offsets
                        .get(usize::from(ch.wave_idx))
                        .and_then(|&off| seg.get(usize::from(off)..usize::from(off) + 16))
                        .and_then(|s| <[u8; 16]>::try_from(s).ok())
                        .unwrap_or(DEFAULT_SQUARE_WAVE);
                    sink.load_wave(cycle, ch.hw_ch, &wave);
                }
                if ch.last_pitch != ch.pitch {
                    ch.last_pitch = ch.pitch;
                    sink.write_pitch(cycle, ch.hw_ch, ch.pitch);
                }
                if ch.is_noise && hc == 3 {
                    ctrl |= 0x80;
                }
                if ch.is_sweep && hc == 2 {
                    ctrl |= 0x40;
                }
                let v = ch.env_vol & 0x0f;
                let left = v.min(ch.pan >> 4);
                let right = v.min(ch.pan & 0x0f);
                hw_vol[hc] = (left << 4) | right;
            }
        }

        if ctrl != last_ctrl {
            last_ctrl = ctrl;
            sink.write_port(cycle, 0x90, ctrl);
        }
        for (hc, &vol) in hw_vol.iter().enumerate() {
            if vol != last_vol[hc] {
                last_vol[hc] = vol;
                sink.write_port(cycle, 0x88 + hc as u8, vol);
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

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let code_base = 0x1000usize;
        let data_seg: u16 = 0xf000;
        let seg_off = linear_seg_to_file_offset(rom.len(), data_seg).unwrap();

        // Song table load before INTERP_SIG.
        let song_tbl: u16 = 0x0190;
        let s_pos = code_base;
        rom[s_pos..s_pos + 8].copy_from_slice(&[
            0xba,
            data_seg as u8,
            (data_seg >> 8) as u8,
            0x8e,
            0xc2,
            0xbb,
            song_tbl as u8,
            (song_tbl >> 8) as u8,
        ]);
        rom[s_pos + 8..s_pos + 8 + SONG_TBL_TAIL.len()].copy_from_slice(&SONG_TBL_TAIL);

        // Wave table load before INTERP_SIG.
        let wave_tbl: u16 = 0x0170;
        let w_pos = code_base + 0x40;
        rom[w_pos..w_pos + 8].copy_from_slice(&[
            0xba,
            data_seg as u8,
            (data_seg >> 8) as u8,
            0x8e,
            0xda,
            0xbb,
            wave_tbl as u8,
            (wave_tbl >> 8) as u8,
        ]);
        rom[w_pos + 8..w_pos + 8 + WAVE_TBL_TAIL.len()].copy_from_slice(&WAVE_TBL_TAIL);

        // INTERP_SIG + pitch load.
        let sig_pos = code_base + 0x100;
        rom[sig_pos..sig_pos + INTERP_SIG.len()].copy_from_slice(&INTERP_SIG);
        let p = sig_pos + 0x24;
        rom[p..p + 8].copy_from_slice(&[
            0xbe,
            data_seg as u8,
            (data_seg >> 8) as u8,
            0x8e,
            0xc6,
            0xbf,
            0x00,
            0x00,
        ]);
        rom[p + 8..p + 13].copy_from_slice(&PITCH_LOAD_TAIL);

        // 96-word pitch table at seg_off + 0x0000.
        for i in 0..PITCH_TABLE_LEN {
            let period = (0x0400u16 + (i as u16) * 4).min(0x07f0);
            rom[seg_off + i * 2..seg_off + i * 2 + 2].copy_from_slice(&period.to_le_bytes());
        }
        // Wave data at 0x0100, pointer at 0x0170.
        rom[seg_off + 0x100..seg_off + 0x110].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        rom[seg_off + 0x170..seg_off + 0x172].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[seg_off + 0x172..seg_off + 0x174].copy_from_slice(&0xffffu16.to_le_bytes());

        // Song 0 pointer at 0x0190 -> header at 0x0200.
        rom[seg_off + 0x190..seg_off + 0x192].copy_from_slice(&0x0200u16.to_le_bytes());
        rom[seg_off + 0x192..seg_off + 0x194].copy_from_slice(&0xffffu16.to_le_bytes());
        // Header: ch_mask=0x01 (BGM ch0), prio=1, stream=0x0210.
        rom[seg_off + 0x200] = 0x01;
        rom[seg_off + 0x201] = 0x01;
        rom[seg_off + 0x202..seg_off + 0x204].copy_from_slice(&0x0210u16.to_le_bytes());
        // Stream: tempo=4, wave=0, vol=0xF0, atk=0x0F, dec=0x0F, pan=0xFF, oct=2, notes, end.
        let stream: [u8; 19] = [
            0xf6, 0x04, 0xed, 0x00, 0xe9, 0xf0, 0xf0, 0x0f, 0xf1, 0x0f, 0xf3, 0xff, 0xe2, 0x04,
            0x44, 0x74, 0xc2, 0x04, 0xff,
        ];
        rom[seg_off + 0x210..seg_off + 0x210 + stream.len()].copy_from_slice(&stream);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_sun_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_sun_psg(&rom).expect("discover synthetic tri-psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(disc.tracks[0].is_bgm);
        let wav = render_sun_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
