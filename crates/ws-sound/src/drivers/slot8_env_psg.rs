//! 8-slot envelope/vibrato/sweep PSG sound driver discovery and bounded preview synthesizer.
//!
//! Architecture:
//! - Single 64 KiB resident segment containing code, lookup tables, song pointer table,
//!   and per-channel byte-stream sequences.
//! - Song pointer table holds `u16` offsets into the segment; each song header is a
//!   sequence of 3-byte records `(slot_index: u8, seq_offset: u16)` terminated by `0xFF`.
//! - Up to 8 slots (`0..3` BGM, `4..7` SFX), mapped to hardware PSG channels `slot & 3`.
//! - Supports 16-byte custom waveforms, 8-step volume envelopes, pitch sweep/portamento,
//!   16-step vibrato, stereo pan table, noise control, nested loops (`0xFB`/`0xF8`),
//!   subroutine calls (`0xFD`/`0xFF`), and infinite loop points (`0xFC`/`0xFE`).

#![forbid(unsafe_code)]

use crate::drivers::common::{find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Maximum song entries scanned from the pointer table.
const MAX_SONGS: usize = 128;
/// Maximum sequence opcodes processed per slot per VBlank tick.
const MAX_OPS_PER_TICK: usize = 256;
/// Trailing silence ticks after all active slots finish.
const SILENCE_TAIL_TICKS: usize = 15;
/// Maximum call/loop nesting depth per slot.
const STACK_DEPTH: usize = 4;

/// Signature in the song-start routine:
/// `cli; push ds; push es; push bp; push di; push si; mov ax, 0x0780; mov bp, ax;`
/// `mov ax, 0x1000; mov ds, ax; mov al, 0x1c; out 0x8f, al; in al, 0x90; and al, 0x7f; out 0x90, al`
const START_SIG: &[u8] = &[
    0xfa, 0x1e, 0x06, 0x55, 0x57, 0x56, 0xb8, 0x80, 0x07, 0x8b, 0xe8, 0xb8, 0x00, 0x10, 0x8e, 0xd8,
    0xb0, 0x1c, 0xe6, 0x8f, 0xe4, 0x90, 0x24, 0x7f, 0xe6, 0x90,
];

/// Signature in the instrument/waveform loader (`mov al, [si+0x713b]; mov bx, 0; mov bl, al; add bx, bx; add bx, bx`).
const INST_LOADER_SIG: &[u8] = &[
    0x8a, 0x84, 0x3b, 0x71, 0xbb, 0x00, 0x00, 0x8a, 0xd8, 0x03, 0xdb, 0x03, 0xdb,
];

/// Signature in the pitch lookup helper (`mov bx, 0; mov bl, [bp+6]; add bx, bx; add bx, ax; mov ax, cs:[bx + pitch_table]`).
const PITCH_LOOKUP_SIG: &[u8] = &[
    0xbb, 0x00, 0x00, 0x8a, 0x5e, 0x06, 0x03, 0xdb, 0x03, 0xd8, 0x2e, 0x8b, 0x87,
];

/// Signature in the volume envelope updater (`mov ax, 0x000f; mov [bp+0x1e], ax; mov al, [si+0x7131]`).
const ENV_UPDATE_SIG: &[u8] = &[0xb8, 0x0f, 0x00, 0x89, 0x46, 0x1e, 0x8a, 0x84, 0x31, 0x71];

/// One discovered song entry.
#[derive(Debug, Clone)]
pub struct Slot8EnvSong {
    pub song_id: u16,
    pub header_offset: u16,
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for the 8-slot envelope PSG driver.
#[derive(Debug, Clone)]
pub struct Slot8EnvDiscovery {
    pub segment_file_offset: usize,
    pub song_table: u16,
    pub pitch_table: u16,
    pub env_table: u16,
    pub inst_table: u16,
    pub wave_table: u16,
    pub vib_table: u16,
    pub vol_atten_table: u16,
    pub pan_table: u16,
    pub songs: Vec<Slot8EnvSong>,
}

impl Slot8EnvDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, song)| {
                let mut hw_ch: Vec<u8> = song.channels.iter().map(|&(s, _)| s & 3).collect();
                hw_ch.sort_unstable();
                hw_ch.dedup();
                let is_sfx = song.channels.len() == 1 && song.channels[0].0 >= 3;
                let (kind, name, estimated_seconds) = if is_sfx {
                    sfx_num += 1;
                    ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
                } else {
                    bgm_num += 1;
                    ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
                };
                DiscoveredTrack {
                    index: idx,
                    name,
                    offset: self
                        .segment_file_offset
                        .saturating_add(usize::from(song.header_offset)),
                    first_track: song.song_id,
                    track_count: song.channels.len() as u16,
                    channels: hw_ch,
                    estimated_seconds,
                    kind,
                }
            })
            .collect()
    }
}

/// True when a sequence stream terminates (`0xFF`) within its initial commands
/// without emitting any audible note.
fn is_immediate_stop_stub(seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    for _ in 0..16 {
        let Some(&op) = seg.get(pos) else {
            return true;
        };
        match op {
            0x00 => pos = pos.saturating_add(1),
            0xc0 => pos = pos.saturating_add(2), // rest
            0xd0 => pos = pos.saturating_add(3),
            0xe0 | 0xe1 | 0xe9 | 0xea | 0xeb | 0xf7 | 0xf9 | 0xfa | 0xfb => {
                pos = pos.saturating_add(2);
            }
            0xe2 | 0xe8 | 0xec => pos = pos.saturating_add(4),
            0xe3 | 0xe5 | 0xe7 | 0xf8 => pos = pos.saturating_add(1),
            0xe4 | 0xe6 | 0xfc => pos = pos.saturating_add(3),
            0xfd | 0xfe => return false, // subroutine or loop
            0xff => return true,         // immediate end
            _ => return false,           // note byte!
        }
    }
    false
}

/// Parse song table entries starting at `song_table` inside `seg`.
fn scan_songs(seg: &[u8], song_table: u16) -> Vec<Slot8EnvSong> {
    let table_start = usize::from(song_table);
    let mut min_hdr = usize::MAX;
    let mut songs = Vec::new();

    for idx in 0..MAX_SONGS {
        let ptr_pos = table_start.saturating_add(idx * 2);
        if ptr_pos.saturating_add(2) > seg.len() || ptr_pos >= min_hdr {
            break;
        }
        let Some(hdr_off) = read_u16_le(seg, ptr_pos) else {
            break;
        };
        let hdr_pos = usize::from(hdr_off);
        if hdr_pos < table_start.saturating_add(2) || hdr_pos >= seg.len() {
            break;
        }
        if hdr_pos < min_hdr {
            min_hdr = hdr_pos;
        }

        let mut channels = Vec::new();
        let mut p = hdr_pos;
        let mut valid = true;
        for _ in 0..8 {
            let Some(&slot) = seg.get(p) else {
                valid = false;
                break;
            };
            if slot == 0xff {
                break;
            }
            if slot >= 8 {
                valid = false;
                break;
            }
            let Some(seq_off) = read_u16_le(seg, p.saturating_add(1)) else {
                valid = false;
                break;
            };
            if usize::from(seq_off) >= seg.len() {
                valid = false;
                break;
            }
            channels.push((slot, seq_off));
            p = p.saturating_add(3);
        }
        if !valid || channels.is_empty() {
            continue;
        }
        if channels
            .iter()
            .all(|&(_, seq_off)| is_immediate_stop_stub(seg, seq_off))
        {
            continue;
        }
        songs.push(Slot8EnvSong {
            song_id: idx as u16,
            header_offset: hdr_off,
            channels,
        });
    }
    songs
}

/// Discover the 8-slot envelope PSG driver in `rom`.
pub fn discover_slot8_env_psg(rom: &[u8]) -> Result<Slot8EnvDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for 8-slot envelope PSG".into(),
        ));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], START_SIG) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        let seg_off = match_pos & !0xffffusize;
        let seg_end = seg_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_off..seg_end];

        // Extract song_table from `mov bx, imm16; mov ax, cs:[bx+di]` (`bb <lo> <hi> 2e 8b 01`)
        let after_start = (match_pos - seg_off).saturating_add(START_SIG.len());
        let scan_end = after_start.saturating_add(48).min(seg.len());
        let Some(window) = seg.get(after_start..scan_end) else {
            continue;
        };
        let song_table = window.windows(6).find_map(|w| {
            if w[0] == 0xbb && w[3] == 0x2e && w[4] == 0x8b && w[5] == 0x01 {
                Some(u16::from_le_bytes([w[1], w[2]]))
            } else {
                None
            }
        });
        let Some(song_table) = song_table else {
            continue;
        };

        // Extract pitch_table from PITCH_LOOKUP_SIG + u16
        let pitch_table = find_subslice(seg, PITCH_LOOKUP_SIG)
            .and_then(|p| read_u16_le(seg, p + PITCH_LOOKUP_SIG.len()));
        let Some(pitch_table) = pitch_table else {
            continue;
        };

        // Extract inst_table & wave_table from INST_LOADER_SIG
        let (inst_table, wave_table) = match find_subslice(seg, INST_LOADER_SIG) {
            Some(p) => {
                let win = &seg[p..p.saturating_add(128).min(seg.len())];
                let inst = win.windows(5).find_map(|w| {
                    if w[0] == 0x2e && w[1] == 0x8a && w[2] == 0x87 {
                        Some(u16::from_le_bytes([w[3], w[4]]))
                    } else {
                        None
                    }
                });
                // Wave table follows `add ax, <wave_table>` (`05 <lo> <hi> 8b d8 b9 08 00`)
                let wave = win.windows(8).find_map(|w| {
                    if w[0] == 0x05
                        && w[3] == 0x8b
                        && w[4] == 0xd8
                        && w[5] == 0xb9
                        && w[6] == 0x08
                        && w[7] == 0x00
                    {
                        Some(u16::from_le_bytes([w[1], w[2]]))
                    } else {
                        None
                    }
                });
                match (inst, wave) {
                    (Some(i), Some(w)) => (i, w),
                    _ => continue,
                }
            }
            None => continue,
        };

        // Extract env_table from ENV_UPDATE_SIG (`bb <lo> <hi>`)
        let env_table = find_subslice(seg, ENV_UPDATE_SIG).and_then(|p| {
            let win = &seg[p..p.saturating_add(48).min(seg.len())];
            win.windows(6).find_map(|w| {
                if w[0] == 0xbb && w[3] == 0xb8 && w[4] == 0x00 && w[5] == 0x00 {
                    Some(u16::from_le_bytes([w[1], w[2]]))
                } else {
                    None
                }
            })
        });
        let Some(env_table) = env_table else {
            continue;
        };

        // Derived/adjacent tables (verified by layout relative to pitch_table & env_table)
        let vib_table = env_table.wrapping_sub(0x10);
        let vol_atten_table = pitch_table.wrapping_sub(0x08);
        // Pan table is at `0xf3f1` (`f413` uses `al & 0xfe` + `0xf3f1`), locate via `24 fe` near `f413`
        let pan_table = seg
            .windows(7)
            .find_map(|w| {
                if w[0] == 0x24 && w[1] == 0xfe && w[2] == 0x8a && w[3] == 0xd8 {
                    // Fallback search for `mov bx, <pan_table>`
                    None
                } else if w[0] == 0x2e
                    && w[1] == 0x8a
                    && w[2] == 0x87
                    && w[5] == 0x2e
                    && w[6] == 0x8a
                {
                    Some(u16::from_le_bytes([w[3], w[4]]))
                } else {
                    None
                }
            })
            .unwrap_or(0xf3f1);

        let songs = scan_songs(seg, song_table);
        if songs.is_empty() {
            continue;
        }

        return Ok(Slot8EnvDiscovery {
            segment_file_offset: seg_off,
            song_table,
            pitch_table,
            env_table,
            inst_table,
            wave_table,
            vib_table,
            vol_atten_table,
            pan_table,
            songs,
        });
    }

    Err(Error::Malformed(
        "8-slot envelope PSG driver not found".into(),
    ))
}

#[derive(Clone)]
struct SlotState {
    active: bool,
    slot_idx: u8,
    seq_ptr: u16,
    loop_point: u16,
    flags1: u8, // bit7=active, bit5=detune, bit4=noise, bit3=key_on, bit2=sweep, bit1=env, bit0=vib
    flags2: u8, // bit6=tie, bit5=noise_delay, bit3=in_loop, bit1=portamento, bit0=transpose
    gate_mode: u8, // 0x7123
    gate_cnt: u8, // 0x7124
    rest_cnt: u8, // 0x7125
    pitch: u16, // 0x7126..27
    base_vol: u8, // 0x7128
    cur_vol: u8, // 0x7129
    vol_offset: i8, // 0x7143
    pan_r: i8,  // 0x7144
    pan_l: i8,  // 0x7145
    inst: u8,   // 0x713b
    detune: i8, // 0x7137
    // Sweep / portamento
    sweep_reload: u8,  // 0x712a
    sweep_cnt: u8,     // 0x712b
    sweep_step: i8,    // 0x712c
    porta_target: u16, // 0x713c
    // Vibrato
    vib_delay_reload: u8, // 0x7141
    vib_delay_cnt: u8,    // 0x7142
    vib_rate_reload: u8,  // 0x712d
    vib_rate_cnt: u8,     // 0x712e
    vib_depth: u8,        // 0x712f
    vib_phase: u8,        // 0x7130
    // Volume envelope
    env_id: u8,          // 0x7131
    env_rate_reload: u8, // 0x7132
    env_rate_cnt: u8,    // 0x7133
    env_step: u8,        // 0x7134
    // Noise
    noise_mode: u8,  // 0x713f
    noise_delay: u8, // 0x7140
    // Stacks
    call_sp: usize,
    call_ret: [u16; STACK_DEPTH],
    loop_sp: usize,
    loop_addr: [u16; STACK_DEPTH],
    loop_cnt: [u8; STACK_DEPTH],
}

impl SlotState {
    fn new(slot_idx: u8, seq_ptr: u16) -> Self {
        Self {
            active: true,
            slot_idx,
            seq_ptr,
            loop_point: seq_ptr,
            flags1: 0x80,
            flags2: 0,
            gate_mode: 0,
            gate_cnt: 0,
            rest_cnt: 0,
            pitch: 0,
            base_vol: 12,
            cur_vol: 12,
            vol_offset: 0,
            pan_r: 0,
            pan_l: 0,
            inst: 0,
            detune: 0,
            sweep_reload: 0,
            sweep_cnt: 0,
            sweep_step: 0,
            porta_target: 0,
            vib_delay_reload: 0,
            vib_delay_cnt: 0,
            vib_rate_reload: 0,
            vib_rate_cnt: 0,
            vib_depth: 0,
            vib_phase: 0,
            env_id: 0,
            env_rate_reload: 0,
            env_rate_cnt: 0,
            env_step: 0,
            noise_mode: 0,
            noise_delay: 0,
            call_sp: 0,
            call_ret: [0; STACK_DEPTH],
            loop_sp: 0,
            loop_addr: [0; STACK_DEPTH],
            loop_cnt: [0; STACK_DEPTH],
        }
    }

    fn effective_vol(&self) -> u8 {
        let v = i16::from(self.cur_vol) + i16::from(self.vol_offset);
        v.clamp(0, 15) as u8
    }

    fn write_vol(&self, sink: &mut PsgEventSink, cycle: u64, vol: u8) {
        let ch = self.slot_idx & 3;
        let l = (i16::from(vol) + i16::from(self.pan_l)).clamp(0, 15) as u8;
        let r = (i16::from(vol) + i16::from(self.pan_r)).clamp(0, 15) as u8;
        sink.write_port(cycle, 0x88 + ch, (l << 4) | r);
    }

    fn key_off(&mut self, sink: &mut PsgEventSink, cycle: u64) {
        self.flags1 &= !0x08;
        let ch = self.slot_idx & 3;
        sink.write_port(cycle, 0x88 + ch, 0);
    }

    fn write_pitch_and_noise(&self, sink: &mut PsgEventSink, cycle: u64) {
        let ch = self.slot_idx & 3;
        sink.write_pitch(cycle, ch, self.pitch);
        if (self.flags1 & 0x10) != 0 && ch == 3 {
            let ctrl = sink.snd_ctrl | 0x80;
            sink.write_port(cycle, 0x90, ctrl);
            sink.write_port(cycle, 0x8e, (self.noise_mode & 7) | 0x18);
        }
    }

    fn key_on(&mut self, sink: &mut PsgEventSink, cycle: u64) {
        self.flags1 |= 0x08;
        self.write_pitch_and_noise(sink, cycle);
        let vol = self.effective_vol();
        self.write_vol(sink, cycle, vol);
    }

    fn reset_note_fx(&mut self, sink: &mut PsgEventSink, cycle: u64) {
        if (self.flags2 & 0x02) != 0 {
            self.flags1 &= !0x04;
            self.flags2 &= !0x02;
        }
        self.key_off(sink, cycle);
        self.cur_vol = self.base_vol;
        self.vib_delay_cnt = self.vib_delay_reload;
        self.sweep_cnt = self.sweep_reload;
        self.env_rate_cnt = self.env_rate_reload;
        self.vib_rate_cnt = self.vib_rate_reload;
        self.env_step = 0;
        self.vib_phase = 0;
    }

    fn lookup_pitch(seg: &[u8], pitch_table: u16, note_byte: u8) -> u16 {
        let oct = usize::from(note_byte >> 4);
        let semi = usize::from(note_byte & 0x0f);
        let off = usize::from(pitch_table)
            .saturating_add(oct.saturating_mul(24))
            .saturating_add(semi.saturating_mul(2));
        read_u16_le(seg, off).unwrap_or(0)
    }

    fn apply_instrument(
        &mut self,
        seg: &[u8],
        disc: &Slot8EnvDiscovery,
        inst: u8,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        self.inst = inst;
        let inst_off = usize::from(disc.inst_table).saturating_add(usize::from(inst) * 4);
        if let Some(rec) = seg.get(inst_off..inst_off + 4) {
            self.env_rate_reload = rec[0];
            self.env_rate_cnt = rec[0];
            self.env_id = rec[1];
            self.flags1 |= 0x02;
            self.env_step = 0;
        }
        let wave_off = usize::from(disc.wave_table).saturating_add(usize::from(inst) * 16);
        if let Some(wave) = seg.get(wave_off..wave_off + 16) {
            let mut buf = [0u8; 16];
            buf.copy_from_slice(wave);
            sink.load_wave(cycle, self.slot_idx & 3, &buf);
        }
    }

    fn tick_effects(
        &mut self,
        seg: &[u8],
        disc: &Slot8EnvDiscovery,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        // Pitch sweep / portamento
        if (self.flags1 & 0x04) != 0 {
            if self.sweep_cnt == 0 {
                if self.sweep_step >= 0 {
                    self.pitch = self.pitch.wrapping_sub(self.sweep_step as u16);
                    if (self.flags2 & 0x02) != 0 && self.pitch <= self.porta_target {
                        self.pitch = self.porta_target;
                        self.flags1 &= !0x04;
                        self.flags2 &= !0x02;
                    }
                } else {
                    let delta = self.sweep_step.unsigned_abs();
                    self.pitch = self.pitch.wrapping_add(u16::from(delta));
                    if (self.flags2 & 0x02) != 0 && self.pitch >= self.porta_target {
                        self.pitch = self.porta_target;
                        self.flags1 &= !0x04;
                        self.flags2 &= !0x02;
                    }
                }
                if (self.flags1 & 0x08) != 0 {
                    self.write_pitch_and_noise(sink, cycle);
                }
                self.sweep_cnt = self.sweep_reload;
            } else {
                self.sweep_cnt -= 1;
            }
        }

        // Vibrato
        if (self.flags1 & 0x01) != 0 {
            if self.vib_delay_cnt == 0 {
                if self.vib_rate_cnt == 0 {
                    let voff =
                        usize::from(disc.vib_table).saturating_add(usize::from(self.vib_phase));
                    let sign = seg.get(voff).copied().unwrap_or(0);
                    if (sign & 0x80) == 0 {
                        self.pitch = self.pitch.wrapping_add(u16::from(self.vib_depth));
                    } else {
                        self.pitch = self.pitch.wrapping_sub(u16::from(self.vib_depth));
                    }
                    self.vib_phase = (self.vib_phase + 1) & 0x0f;
                    if (self.flags1 & 0x08) != 0 {
                        self.write_pitch_and_noise(sink, cycle);
                    }
                    self.vib_rate_cnt = self.vib_rate_reload;
                } else {
                    self.vib_rate_cnt -= 1;
                }
            } else {
                self.vib_delay_cnt -= 1;
            }
        }

        // Volume envelope
        if (self.flags1 & 0x02) != 0 {
            if self.env_rate_cnt == 0 {
                let eoff = usize::from(disc.env_table)
                    .saturating_add(usize::from(self.env_id) * 8)
                    .saturating_add(usize::from(self.env_step & 7));
                let step_byte = seg.get(eoff).copied().unwrap_or(0);
                let delta = step_byte & 0x0f;
                if (step_byte & 0x80) == 0 {
                    self.cur_vol = self.cur_vol.saturating_sub(delta);
                } else {
                    self.cur_vol = self.cur_vol.saturating_add(delta).min(15);
                }
                self.env_step = self.env_step.wrapping_add(1);
                if self.env_step == 8 {
                    self.env_step = (step_byte >> 4) & 7;
                }
                if (self.flags1 & 0x08) != 0 {
                    let vol = self.effective_vol();
                    self.write_vol(sink, cycle, vol);
                }
                self.env_rate_cnt = self.env_rate_reload;
            } else {
                self.env_rate_cnt -= 1;
            }
        }

        // Delayed noise trigger
        if (self.flags1 & 0x08) != 0 && (self.flags2 & 0x20) != 0 {
            self.noise_delay = self.noise_delay.wrapping_sub(1);
            if self.noise_delay == 0 {
                self.flags1 |= 0x10;
                self.flags2 &= !0x20;
                self.key_on(sink, cycle);
            }
        }
    }

    fn process_commands(
        &mut self,
        seg: &[u8],
        disc: &Slot8EnvDiscovery,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        for _ in 0..MAX_OPS_PER_TICK {
            if !self.active || sink.is_full() {
                break;
            }
            let pos = usize::from(self.seq_ptr);
            let Some(&op) = seg.get(pos) else {
                self.active = false;
                self.key_off(sink, cycle);
                break;
            };

            match op {
                0x00 => {
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                0xc0 => {
                    // Rest
                    self.key_off(sink, cycle);
                    self.rest_cnt = seg.get(pos + 1).copied().unwrap_or(1);
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                    break;
                }
                0xd0 => {
                    self.seq_ptr = self.seq_ptr.wrapping_add(3);
                }
                0xe0 => {
                    // Set instrument
                    self.reset_note_fx(sink, cycle);
                    let inst = seg.get(pos + 1).copied().unwrap_or(0);
                    self.apply_instrument(seg, disc, inst, sink, cycle);
                    let adv = if inst == 0xff { 6 } else { 2 };
                    self.seq_ptr = self.seq_ptr.wrapping_add(adv);
                }
                0xe1 => {
                    // Set volume (0x00..0x0f direct, >=0x80 relative to instrument default)
                    self.reset_note_fx(sink, cycle);
                    let arg = seg.get(pos + 1).copied().unwrap_or(12);
                    let vol = if (arg & 0x80) != 0 {
                        let inst_off =
                            usize::from(disc.inst_table).saturating_add(usize::from(self.inst) * 4);
                        let inst_vol = seg.get(inst_off + 2).copied().unwrap_or(12);
                        let idx = usize::from(((arg >> 4).wrapping_sub(8)) & 7);
                        let atten = seg
                            .get(usize::from(disc.vol_atten_table).saturating_add(idx))
                            .copied()
                            .unwrap_or(0);
                        inst_vol.saturating_sub(atten)
                    } else {
                        arg.min(15)
                    };
                    self.base_vol = vol;
                    self.cur_vol = vol;
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xe2 => {
                    // Vibrato on
                    self.flags1 |= 0x01;
                    let rate = seg.get(pos + 1).copied().unwrap_or(1);
                    self.vib_rate_reload = rate;
                    self.vib_rate_cnt = rate;
                    self.vib_depth = seg.get(pos + 2).copied().unwrap_or(0);
                    let delay = seg.get(pos + 3).copied().unwrap_or(0);
                    self.vib_delay_reload = delay;
                    self.vib_delay_cnt = delay;
                    self.seq_ptr = self.seq_ptr.wrapping_add(4);
                }
                0xe3 => {
                    self.flags1 &= !0x01;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                0xe4 => {
                    // Pitch sweep on
                    self.flags1 |= 0x04;
                    let rate = seg.get(pos + 1).copied().unwrap_or(1);
                    self.sweep_reload = rate;
                    self.sweep_cnt = rate;
                    self.sweep_step = seg.get(pos + 2).copied().unwrap_or(0) as i8;
                    self.seq_ptr = self.seq_ptr.wrapping_add(3);
                }
                0xe5 => {
                    self.flags1 &= !0x04;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                0xe6 => {
                    // Volume envelope on
                    self.flags1 |= 0x02;
                    let rate = seg.get(pos + 1).copied().unwrap_or(1);
                    self.env_rate_reload = rate;
                    self.env_rate_cnt = rate;
                    self.env_id = seg.get(pos + 2).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(3);
                }
                0xe7 => {
                    self.flags1 &= !0x02;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                0xe8 => {
                    // Portamento note
                    self.reset_note_fx(sink, cycle);
                    let rate = seg.get(pos + 1).copied().unwrap_or(1);
                    self.sweep_reload = rate;
                    self.sweep_cnt = rate;
                    self.flags1 |= 0x04;
                    self.flags2 |= 0x02;
                    self.sweep_step = seg.get(pos + 2).copied().unwrap_or(0) as i8;
                    let target_note = seg.get(pos + 3).copied().unwrap_or(0);
                    self.porta_target = Self::lookup_pitch(seg, disc.pitch_table, target_note);
                    self.seq_ptr = self.seq_ptr.wrapping_add(4);
                    // Immediately read following note
                    self.play_note(seg, disc, sink, cycle);
                    break;
                }
                0xe9 => {
                    // Detune
                    let d = seg.get(pos + 1).copied().unwrap_or(0) as i8;
                    self.detune = d;
                    if d == 0 {
                        self.flags1 &= !0x20;
                    } else {
                        self.flags1 |= 0x20;
                    }
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xea => {
                    let t = seg.get(pos + 1).copied().unwrap_or(0);
                    if t == 0 {
                        self.flags2 &= !0x01;
                    } else {
                        self.flags2 |= 0x01;
                    }
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xeb => {
                    self.vol_offset = seg.get(pos + 1).copied().unwrap_or(0) as i8;
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xec => {
                    // Noise mode
                    self.flags2 &= !0x10;
                    let mode = seg.get(pos + 1).copied().unwrap_or(0);
                    if mode == 0 {
                        self.flags1 &= !0x10;
                        let ctrl = sink.snd_ctrl & 0x7f;
                        sink.write_port(cycle, 0x90, ctrl);
                    } else {
                        if mode == 2 {
                            self.flags2 |= 0x10;
                        }
                        self.flags1 |= 0x10;
                        self.noise_mode = seg.get(pos + 2).copied().unwrap_or(0);
                        self.noise_delay = seg.get(pos + 3).copied().unwrap_or(0);
                        if self.noise_delay != 0 {
                            self.flags1 &= !0x10;
                            self.flags2 |= 0x20;
                        }
                    }
                    self.seq_ptr = self.seq_ptr.wrapping_add(4);
                }
                0xf7 => {
                    // Stereo pan
                    let arg = seg.get(pos + 1).copied().unwrap_or(0) & 0xfe;
                    let poff = usize::from(disc.pan_table).saturating_add(usize::from(arg));
                    if let Some(pair) = seg.get(poff..poff + 2) {
                        self.pan_r = pair[0] as i8;
                        self.pan_l = pair[1] as i8;
                    }
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xf8 => {
                    // Loop end
                    if self.loop_sp > 0 {
                        let idx = self.loop_sp - 1;
                        if self.loop_cnt[idx] == 0 {
                            self.loop_sp = idx;
                            if self.loop_sp == 0 {
                                self.flags2 &= !0x08;
                            }
                            self.seq_ptr = self.seq_ptr.wrapping_add(1);
                        } else {
                            self.loop_cnt[idx] -= 1;
                            self.seq_ptr = self.loop_addr[idx];
                        }
                    } else {
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                }
                0xf9 => {
                    self.gate_mode = seg.get(pos + 1).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xfa => {
                    self.seq_ptr = self.seq_ptr.wrapping_add(2);
                }
                0xfb => {
                    // Loop start
                    let count = seg.get(pos + 1).copied().unwrap_or(1);
                    let target = self.seq_ptr.wrapping_add(2);
                    if self.loop_sp < STACK_DEPTH {
                        self.flags2 |= 0x08;
                        self.loop_addr[self.loop_sp] = target;
                        self.loop_cnt[self.loop_sp] = count.saturating_sub(1);
                        self.loop_sp += 1;
                    }
                    self.seq_ptr = target;
                }
                0xfc => {
                    // Set infinite loop point
                    if let Some(addr) = read_u16_le(seg, pos + 1) {
                        self.loop_point = addr;
                    }
                    self.seq_ptr = self.seq_ptr.wrapping_add(3);
                }
                0xfd => {
                    // Subroutine call
                    let ret = self.seq_ptr.wrapping_add(3);
                    let target = read_u16_le(seg, pos + 1).unwrap_or(ret);
                    if self.call_sp < STACK_DEPTH {
                        self.call_ret[self.call_sp] = ret;
                        self.call_sp += 1;
                        self.seq_ptr = target;
                    } else {
                        self.seq_ptr = ret;
                    }
                }
                0xfe => {
                    // Jump to infinite loop point
                    self.seq_ptr = self.loop_point;
                }
                0xff => {
                    // Return from subroutine or stop slot
                    if self.call_sp > 0 {
                        self.call_sp -= 1;
                        self.seq_ptr = self.call_ret[self.call_sp];
                    } else {
                        self.reset_note_fx(sink, cycle);
                        self.flags1 = 0;
                        self.active = false;
                        break;
                    }
                }
                _ => {
                    // Note event
                    if (self.flags2 & 0x40) != 0 {
                        // Tied note continuation
                        self.flags2 &= !0x40;
                        let dur = seg.get(pos + 1).copied().unwrap_or(1);
                        let gate = seg.get(pos + 2).copied().unwrap_or(dur);
                        self.gate_cnt = gate;
                        if dur == gate {
                            self.flags2 |= 0x40;
                        }
                        self.rest_cnt = dur.saturating_sub(gate);
                        if (self.flags1 & 0x08) != 0 {
                            self.write_pitch_and_noise(sink, cycle);
                            let vol = self.effective_vol();
                            self.write_vol(sink, cycle, vol);
                        }
                        self.seq_ptr = self.seq_ptr.wrapping_add(3);
                    } else {
                        self.reset_note_fx(sink, cycle);
                        self.play_note(seg, disc, sink, cycle);
                    }
                    break;
                }
            }
        }
    }

    fn play_note(
        &mut self,
        seg: &[u8],
        disc: &Slot8EnvDiscovery,
        sink: &mut PsgEventSink,
        cycle: u64,
    ) {
        let pos = usize::from(self.seq_ptr);
        let note_byte = seg.get(pos).copied().unwrap_or(0);
        let dur = seg.get(pos + 1).copied().unwrap_or(1);
        if self.gate_mode == 0 {
            let gate = seg.get(pos + 2).copied().unwrap_or(dur);
            self.gate_cnt = gate;
            if dur == gate {
                self.flags2 |= 0x40;
            }
            self.rest_cnt = dur.saturating_sub(gate);
        } else {
            let gate = dur.saturating_sub(self.gate_mode);
            self.gate_cnt = gate;
            self.rest_cnt = dur.saturating_sub(gate);
        }

        let mut p = Self::lookup_pitch(seg, disc.pitch_table, note_byte);
        if (self.flags1 & 0x20) != 0 {
            let delta = u16::from(self.detune.unsigned_abs() >> 1);
            p = p.wrapping_add(delta);
        }
        self.pitch = p;
        self.key_on(sink, cycle);
        let adv = if self.gate_mode != 0 { 2 } else { 3 };
        self.seq_ptr = self.seq_ptr.wrapping_add(adv);
    }

    fn tick(&mut self, seg: &[u8], disc: &Slot8EnvDiscovery, sink: &mut PsgEventSink, cycle: u64) {
        if !self.active {
            return;
        }
        self.tick_effects(seg, disc, sink, cycle);
        if self.gate_cnt == 0 {
            if self.rest_cnt == 0 {
                self.process_commands(seg, disc, sink, cycle);
            } else {
                self.rest_cnt -= 1;
                if self.slot_idx > 3 || (self.flags1 & 0x08) != 0 {
                    self.key_off(sink, cycle);
                }
            }
        } else {
            self.gate_cnt -= 1;
        }
    }
}

/// Synthesize one discovered 8-slot envelope PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_slot8_env_track_wav(
    rom: &[u8],
    disc: &Slot8EnvDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let seg_end = disc
        .segment_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seg = rom
        .get(disc.segment_file_offset..seg_end)
        .ok_or_else(|| Error::Malformed("8-slot envelope PSG segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.push_waves(0);
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
        sink.write_pitch(0, ch, 0);
    }

    let mut slots: Vec<SlotState> = song
        .channels
        .iter()
        .map(|&(slot_idx, seq_off)| SlotState::new(slot_idx, seq_off))
        .collect();

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;
    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        for slot in &mut slots {
            slot.tick(seg, disc, &mut sink, cycle);
        }
        simulated_ticks = tick + 1;
        if slots.iter().all(|s| !s.active) {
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
        let mut rom = vec![0u8; 0x10000];
        // Place START_SIG at 0xf400
        rom[0xf400..0xf400 + START_SIG.len()].copy_from_slice(START_SIG);
        let p = 0xf400 + START_SIG.len();
        // mov bx, 0xd000; mov ax, cs:[bx+di]
        rom[p..p + 6].copy_from_slice(&[0xbb, 0x00, 0xd0, 0x2e, 0x8b, 0x01]);

        // Place PITCH_LOOKUP_SIG at 0xef00 -> pitch_table = 0xd800
        rom[0xef00..0xef00 + PITCH_LOOKUP_SIG.len()].copy_from_slice(PITCH_LOOKUP_SIG);
        rom[0xef00 + PITCH_LOOKUP_SIG.len()..0xef00 + PITCH_LOOKUP_SIG.len() + 2]
            .copy_from_slice(&0xd800u16.to_le_bytes());

        // Place INST_LOADER_SIG at 0xf100 -> inst_table = 0xda00, wave_table = 0xdb00
        rom[0xf100..0xf100 + INST_LOADER_SIG.len()].copy_from_slice(INST_LOADER_SIG);
        let q = 0xf100 + INST_LOADER_SIG.len();
        rom[q..q + 5].copy_from_slice(&[0x2e, 0x8a, 0x87, 0x00, 0xda]);
        rom[q + 8..q + 16].copy_from_slice(&[0x05, 0x00, 0xdb, 0x8b, 0xd8, 0xb9, 0x08, 0x00]);

        // Place ENV_UPDATE_SIG at 0xf700 -> env_table = 0xd900
        rom[0xf700..0xf700 + ENV_UPDATE_SIG.len()].copy_from_slice(ENV_UPDATE_SIG);
        let r = 0xf700 + ENV_UPDATE_SIG.len();
        rom[r..r + 6].copy_from_slice(&[0xbb, 0x00, 0xd9, 0xb8, 0x00, 0x00]);

        // Pitch table at 0xd800: octave 4 note 0..3
        for n in 0..12u16 {
            let off = 0xd800 + 4 * 24 + usize::from(n) * 2;
            rom[off..off + 2].copy_from_slice(&(1800u16 - n * 20).to_le_bytes());
        }
        // Instrument 0 at 0xda00: env_rate=4, env_id=0, default_vol=12, pad=0
        rom[0xda00..0xda04].copy_from_slice(&[4, 0, 12, 0]);
        // Wave 0 at 0xdb00: square wave
        rom[0xdb00..0xdb08].fill(0x00);
        rom[0xdb08..0xdb10].fill(0xff);

        // Song table at 0xd000: 2 entries (song 0 = stop stub, song 1 = audible)
        rom[0xd000..0xd002].copy_from_slice(&0xd010u16.to_le_bytes());
        rom[0xd002..0xd004].copy_from_slice(&0xd018u16.to_le_bytes());
        // Header 0 (stub): slot 0 -> 0xd030 (`c0 02 ff`)
        rom[0xd010..0xd014].copy_from_slice(&[0, 0x30, 0xd0, 0xff]);
        rom[0xd030..0xd033].copy_from_slice(&[0xc0, 0x02, 0xff]);
        // Header 1 (real): slot 0 -> 0xd040
        rom[0xd018..0xd01c].copy_from_slice(&[0, 0x40, 0xd0, 0xff]);
        rom[0xd040..0xd04b].copy_from_slice(&[
            0xe0, 0x00, // inst 0
            0xe1, 0x0c, // vol 12
            0x40, 0x10, 0x0e, // note oct4 C, dur 16, gate 14
            0x44, 0x10, 0x0e, // note oct4 E, dur 16, gate 14
            0xff, // end
        ]);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_slot8_env() {
        let rom = build_synthetic_rom();
        let disc = discover_slot8_env_psg(&rom).expect("should discover driver");
        assert_eq!(disc.songs.len(), 1, "stub song should be filtered out");
        assert_eq!(disc.songs[0].song_id, 1);

        let wav = render_slot8_env_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let (chunks, _) = wav[44..].as_chunks::<2>();
        let peak = chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "rendered WAV should be audible, peak={peak}");
    }

    #[test]
    fn start_sig_straddling_64k_boundary_does_not_panic() {
        let mut rom = vec![0u8; 0x20000];
        let straddle_off = 0xfff5usize;
        rom[straddle_off..straddle_off + START_SIG.len()].copy_from_slice(START_SIG);
        assert!(discover_slot8_env_psg(&rom).is_err());
    }
}
