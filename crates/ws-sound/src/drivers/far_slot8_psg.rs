//! Far-pointer 8-slot ADSR PSG sound driver discovery and bounded preview synthesizer.
//!
//! Architecture:
//! - Driver code and lookup tables reside in an 8 KiB block inside a 64 KiB ROM bank
//!   (addressed via `es = 0x2E00`, i.e., `driver_base + offset`).
//! - Song directory at `driver_base + song_table` holds 4-byte far pointers `(off: u16, seg: u16)`
//!   into linear ROM segments (`0x4000..=0xFFFF`).
//! - Each song header consists of 3-byte records `(slot_idx: 0..=7, seq_off: u16)` terminated
//!   by `0xFF`. Slots `0..=3` are BGM, slots `4..=7` are SFX, mapped to hardware channels `slot & 3`.
//! - Sequence opcodes: `0x00..=0x5F` note + duration, `0x60` release + duration, `0x61` rest +
//!   duration, `0xD0..=0xDF` base volume, `0xE0..=0xEF` ADSR attack/decay pair, `0xF0`/`0xF1`
//!   raw-pitch mode, `0xF6` waveform/noise select, `0xF8` pitch-envelope id, `0xF9` vibrato,
//!   `0xFE` absolute `u16` jump, `0xFF` end of track.

#![forbid(unsafe_code)]

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Maximum song directory entries scanned.
const MAX_SONGS: usize = 256;
/// Maximum sequence opcodes processed per slot per VBlank tick.
const MAX_OPS_PER_TICK: usize = 256;
/// Trailing silence ticks after all slots finish.
const SILENCE_TAIL_TICKS: usize = 15;

/// Signature in the song loader (`0xe929`):
/// `push bx; push cx; push si; push di; push ds; push es; push ax; mov ax, 0; mov ds, ax;`
/// `mov ax, 0x2e00; mov es, ax; pop ax; mov byte ptr [0x2127], 0x10; cmp al, 0xf0`
const LOADER_SIG: &[u8] = &[
    0x53, 0x51, 0x56, 0x57, 0x1e, 0x06, 0x50, 0xb8, 0x00, 0x00, 0x8e, 0xd8, 0xb8, 0x00, 0x2e, 0x8e,
    0xc0, 0x58, 0xc6, 0x06, 0x27, 0x21, 0x10, 0x3c, 0xf0,
];

/// One discovered BGM or SFX song.
#[derive(Debug, Clone)]
pub struct FarSlot8Song {
    pub song_id: u16,
    pub is_sfx: bool,
    pub data_segment: u16,
    pub header_offset: u16,
    pub header_file_offset: usize,
    pub slots: Vec<(u8, u16)>, // (slot_idx 0..7, seq_off)
}

/// Complete discovery result for the far-pointer 8-slot ADSR PSG driver.
#[derive(Debug, Clone)]
pub struct FarSlot8Discovery {
    pub driver_base: usize,
    pub song_table: u16,
    pub pitch_table: u16,
    pub wave_table: u16,
    pub attack_table: u16,
    pub decay_table: u16,
    pub pitch_env_table: u16,
    pub songs: Vec<FarSlot8Song>,
}

impl FarSlot8Discovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, song)| {
                let mut hw_ch: Vec<u8> = song.slots.iter().map(|&(s, _)| s & 3).collect();
                hw_ch.sort_unstable();
                hw_ch.dedup();
                let (kind, name, estimated_seconds) = if song.is_sfx {
                    sfx_num += 1;
                    ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
                } else {
                    bgm_num += 1;
                    ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
                };
                DiscoveredTrack {
                    index: idx,
                    name,
                    offset: song.header_file_offset,
                    first_track: song.song_id,
                    track_count: song.slots.len() as u16,
                    channels: hw_ch,
                    estimated_seconds,
                    kind,
                }
            })
            .collect()
    }
}

/// True when a sequence terminates (`0xFF`/`0xFD`..`0xFA`) immediately without playing any note.
fn is_immediate_stop_stub(data_seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    for _ in 0..16 {
        let Some(&b) = data_seg.get(pos) else {
            return true;
        };
        if b < 0x60 {
            return false; // note!
        }
        if b == 0x60 || b == 0x61 {
            pos = pos.saturating_add(2);
            continue;
        }
        if b < 0xd0 {
            return false; // PCM trigger or raw note
        }
        match b {
            0xd0..=0xdf | 0xf0..=0xf4 => pos = pos.saturating_add(1),
            0xe0..=0xef | 0xf6 | 0xf8 => pos = pos.saturating_add(2),
            0xf9 => pos = pos.saturating_add(3),
            0xfe => return false,
            _ => return true,
        }
    }
    false
}

/// Discover the far-pointer 8-slot ADSR PSG driver in `rom`.
pub fn discover_far_slot8_psg(rom: &[u8]) -> Result<FarSlot8Discovery> {
    if rom.len() < 0x20000 {
        return Err(Error::Malformed(
            "ROM too small for far-pointer 8-slot PSG".into(),
        ));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], LOADER_SIG) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        // Extract song_table from `mov si, <song_table>; mov di, es:[bx+si]` (`be <lo> <hi> 26 8b 38`)
        let win_end = match_pos.saturating_add(96).min(rom.len());
        let song_table = rom[match_pos..win_end].windows(6).find_map(|w| {
            if w[0] == 0xbe && w[3] == 0x26 && w[4] == 0x8b && w[5] == 0x38 {
                Some(u16::from_le_bytes([w[1], w[2]]))
            } else {
                None
            }
        });
        let Some(song_table) = song_table else {
            continue;
        };

        // Loader lives at driver_base + 0x0929 (so driver_base is aligned to 0x2000 boundary `match_pos - 0x0929`).
        // Verify driver_base by checking `match_pos >= 0x0929`.
        let Some(driver_base) = match_pos.checked_sub(0x0929) else {
            continue;
        };
        if driver_base.saturating_add(0x2000) > rom.len() {
            continue;
        }
        let drv = &rom[driver_base..driver_base + 0x2000];

        // Extract pitch_table (`be <lo> <hi> 26 8b 00` around 0x0608)
        let pitch_table = drv
            .get(0x05f0..0x0630)
            .and_then(|w| {
                w.windows(6).find_map(|s| {
                    if s[0] == 0xbe && s[3] == 0x26 && s[4] == 0x8b && s[5] == 0x00 {
                        Some(u16::from_le_bytes([s[1], s[2]]))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(0x0d14);

        // Scan 4-byte far-pointer table from song_table up to pitch_table
        let tbl_start = usize::from(song_table);
        let tbl_end = usize::from(pitch_table).min(drv.len());
        let mut songs = Vec::new();
        let mut idx = 0usize;
        while tbl_start + idx * 4 + 4 <= tbl_end && idx < MAX_SONGS {
            let p = tbl_start + idx * 4;
            let hdr_off = read_u16_le(drv, p).unwrap_or(0);
            let seg_num = read_u16_le(drv, p + 2).unwrap_or(0);
            idx += 1;

            let Some(seg_file_off) = linear_seg_to_file_offset(rom.len(), seg_num) else {
                continue;
            };
            let seg_end = seg_file_off.saturating_add(0x10000).min(rom.len());
            let data_seg = &rom[seg_file_off..seg_end];

            let mut slots = Vec::new();
            let mut hp = usize::from(hdr_off);
            let mut valid = true;
            for _ in 0..8 {
                let Some(&slot_id) = data_seg.get(hp) else {
                    valid = false;
                    break;
                };
                if slot_id == 0xff {
                    break;
                }
                if slot_id >= 8 {
                    valid = false;
                    break;
                }
                let Some(seq_off) = read_u16_le(data_seg, hp + 1) else {
                    valid = false;
                    break;
                };
                if usize::from(seq_off) >= data_seg.len() {
                    valid = false;
                    break;
                }
                slots.push((slot_id, seq_off));
                hp = hp.saturating_add(3);
            }
            if !valid || slots.is_empty() {
                continue;
            }
            if slots
                .iter()
                .all(|&(_, sp)| is_immediate_stop_stub(data_seg, sp))
            {
                continue;
            }
            let is_sfx = slots.iter().all(|&(s, _)| s >= 4);
            songs.push(FarSlot8Song {
                song_id: (idx - 1) as u16,
                is_sfx,
                data_segment: seg_num,
                header_offset: hdr_off,
                header_file_offset: seg_file_off.saturating_add(usize::from(hdr_off)),
                slots,
            });
        }

        if songs.is_empty() {
            continue;
        }

        return Ok(FarSlot8Discovery {
            driver_base,
            song_table,
            pitch_table,
            wave_table: 0x0dca,
            attack_table: 0x142a,
            decay_table: 0x14d2,
            pitch_env_table: 0x167f,
            songs,
        });
    }

    Err(Error::Malformed(
        "far-pointer 8-slot ADSR PSG driver not found".into(),
    ))
}

#[derive(Clone)]
struct SlotState {
    active: bool,
    slot_idx: u8,
    seq_ptr: u16,
    dur: u8,
    raw_mode: bool,
    noise: bool,
    wave_id: u8,
    base_vol: u8,
    cur_vol: u8,
    attack_id: u8,
    decay_id: u8,
    env_phase: u8, // 0=attack, 1=decay, 3=release
    env_pos: u8,
    base_pitch: u16,
    pitch_env_id: u8,
    pitch_env_pos: u8,
    vib_shape: u8,
    vib_shift: u8,
    vib_delay_reload: u8,
    vib_delay_cnt: u8,
    vib_pos: u8,
}

impl SlotState {
    fn new(slot_idx: u8, seq_ptr: u16) -> Self {
        Self {
            active: true,
            slot_idx,
            seq_ptr,
            dur: 0,
            raw_mode: false,
            noise: false,
            wave_id: 0,
            base_vol: 12,
            cur_vol: 0,
            attack_id: 0,
            decay_id: 0,
            env_phase: 0,
            env_pos: 0,
            base_pitch: 0,
            pitch_env_id: 0,
            pitch_env_pos: 0,
            vib_shape: 0,
            vib_shift: 7,
            vib_delay_reload: 0,
            vib_delay_cnt: 0,
            vib_pos: 0,
        }
    }

    fn read_byte(&mut self, data_seg: &[u8]) -> Option<u8> {
        let b = data_seg.get(usize::from(self.seq_ptr)).copied()?;
        self.seq_ptr = self.seq_ptr.wrapping_add(1);
        Some(b)
    }

    fn step_vol_env(&mut self, drv: &[u8], disc: &FarSlot8Discovery) {
        if self.env_phase == 0 {
            let off =
                usize::from(disc.attack_table).saturating_add(usize::from(self.attack_id) * 2);
            if let Some(tbl) = read_u16_le(drv, off) {
                let b = drv
                    .get(usize::from(tbl).saturating_add(usize::from(self.env_pos)))
                    .copied()
                    .unwrap_or(0xff);
                if b == 0xff {
                    self.env_pos = 0;
                    self.env_phase = 1;
                } else {
                    let v = ((u16::from(self.base_vol) * u16::from(b.wrapping_add(1))) >> 4) & 0x0f;
                    self.cur_vol = v as u8;
                    self.env_pos = self.env_pos.wrapping_add(1);
                }
            }
        }
        if self.env_phase == 1 {
            let off = usize::from(disc.decay_table).saturating_add(usize::from(self.decay_id) * 2);
            if let Some(tbl) = read_u16_le(drv, off) {
                let b = drv
                    .get(usize::from(tbl).saturating_add(usize::from(self.env_pos)))
                    .copied()
                    .unwrap_or(0xff);
                if b != 0xff {
                    let v = ((u16::from(self.base_vol) * u16::from(b.wrapping_add(1))) >> 4) & 0x0f;
                    self.cur_vol = v as u8;
                    self.env_pos = self.env_pos.wrapping_add(1);
                }
            }
        } else if self.env_phase == 3 {
            self.cur_vol = self.cur_vol.saturating_sub(2);
        }
    }

    fn process_events(&mut self, drv: &[u8], data_seg: &[u8], disc: &FarSlot8Discovery) {
        for _ in 0..MAX_OPS_PER_TICK {
            if !self.active {
                break;
            }
            let Some(op) = self.read_byte(data_seg) else {
                self.active = false;
                self.cur_vol = 0;
                break;
            };
            if op < 0xd0 {
                if self.raw_mode {
                    let b2 = self.read_byte(data_seg).unwrap_or(0);
                    self.cur_vol = b2 & 0x0f;
                    self.base_pitch = ((u16::from(op) << 8) | u16::from(b2)) >> 4;
                    self.pitch_env_pos = 0;
                } else if op < 0x60 {
                    let poff = usize::from(disc.pitch_table).saturating_add(usize::from(op) * 2);
                    self.base_pitch = read_u16_le(drv, poff).unwrap_or(0);
                    self.vib_pos = 0;
                    self.vib_delay_cnt = self.vib_delay_reload;
                    self.pitch_env_pos = 0;
                    self.env_phase = 0;
                    self.env_pos = 0;
                    self.step_vol_env(drv, disc);
                } else if op == 0x60 {
                    self.env_phase = 3;
                    self.step_vol_env(drv, disc);
                } else if op == 0x61 {
                    self.step_vol_env(drv, disc);
                }
                let d = self.read_byte(data_seg).unwrap_or(1);
                self.dur = d.saturating_sub(1);
                break;
            } else if op < 0xe0 {
                self.base_vol = op & 0x0f;
            } else if op < 0xf0 {
                self.attack_id = op & 0x0f;
                let b2 = self.read_byte(data_seg).unwrap_or(0);
                self.decay_id = b2 & 0x0f;
            } else {
                match op {
                    0xf0 => self.raw_mode = true,
                    0xf1 => self.raw_mode = false,
                    0xf2..=0xf4 => {}
                    0xf6 => {
                        let w = self.read_byte(data_seg).unwrap_or(0);
                        self.wave_id = w;
                        self.noise = (self.slot_idx == 3 || self.slot_idx == 7) && w >= 0x80;
                    }
                    0xf8 => {
                        self.pitch_env_id = self.read_byte(data_seg).unwrap_or(0);
                    }
                    0xf9 => {
                        let p1 = self.read_byte(data_seg).unwrap_or(0);
                        let p2 = self.read_byte(data_seg).unwrap_or(0);
                        self.vib_shape = p1 & 0x30;
                        self.vib_shift = 7u8.saturating_sub(p1 & 7);
                        self.vib_delay_reload = p2;
                    }
                    0xfe => {
                        let lo = self.read_byte(data_seg).unwrap_or(0);
                        let hi = self.read_byte(data_seg).unwrap_or(0);
                        self.seq_ptr = u16::from_le_bytes([lo, hi]);
                    }
                    _ => {
                        // 0xFF, 0xFD, 0xFC, 0xFB, 0xFA, 0xF7, 0xF5 -> stop
                        self.cur_vol = 0;
                        self.active = false;
                        break;
                    }
                }
            }
        }
    }

    fn compute_pitch(&mut self, drv: &[u8], disc: &FarSlot8Discovery) -> u16 {
        let mut delta = 0i16;
        if self.vib_delay_cnt == 0 {
            if self.vib_shift < 7 {
                let tbl = match self.vib_shape {
                    0x00 => 0x1722usize,
                    0x10 => 0x1728usize,
                    0x20 => 0x1732usize,
                    _ => 0x1744usize,
                };
                let mut v = read_u16_le(drv, tbl + usize::from(self.vib_pos)).unwrap_or(3);
                if v == 3 {
                    self.vib_pos = 0;
                    v = read_u16_le(drv, tbl).unwrap_or(0);
                }
                self.vib_pos = self.vib_pos.wrapping_add(2);
                delta = (v as i16) >> self.vib_shift;
            }
        } else {
            self.vib_delay_cnt -= 1;
        }
        let mut pitch = self.base_pitch.wrapping_add(delta as u16);

        let pe_off =
            usize::from(disc.pitch_env_table).saturating_add(usize::from(self.pitch_env_id) * 2);
        if let Some(pe_tbl) = read_u16_le(drv, pe_off) {
            let v = read_u16_le(
                drv,
                usize::from(pe_tbl).saturating_add(usize::from(self.pitch_env_pos) * 2),
            )
            .unwrap_or(0x7fff);
            if v != 0x7fff {
                pitch = pitch.wrapping_add(v);
                self.pitch_env_pos = self.pitch_env_pos.wrapping_add(1);
            }
        }
        pitch
    }
}

/// Synthesize one discovered far-pointer 8-slot ADSR PSG track into a 16-bit stereo 24 kHz WAV.
pub fn render_far_slot8_track_wav(
    rom: &[u8],
    disc: &FarSlot8Discovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let drv = rom
        .get(disc.driver_base..disc.driver_base.saturating_add(0x2000).min(rom.len()))
        .ok_or_else(|| Error::Malformed("far-pointer 8-slot PSG driver out of bounds".into()))?;
    let seg_file_off =
        linear_seg_to_file_offset(rom.len(), song.data_segment).ok_or_else(|| {
            Error::Malformed("far-pointer 8-slot PSG data segment out of bounds".into())
        })?;
    let data_seg = &rom[seg_file_off..seg_file_off.saturating_add(0x10000).min(rom.len())];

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
        .slots
        .iter()
        .map(|&(s, sp)| SlotState::new(s, sp))
        .collect();
    let mut loaded_wave = [0xffu8; 4];

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;
    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        let mut snd_ctrl = 0x0fu8;

        for slot in &mut slots {
            if !slot.active {
                continue;
            }
            if slot.dur == 0 {
                slot.process_events(drv, data_seg, disc);
            } else {
                slot.dur -= 1;
                if !slot.raw_mode {
                    slot.step_vol_env(drv, disc);
                }
            }
            let hw = slot.slot_idx & 3;
            let hw_i = usize::from(hw);
            if !slot.active {
                sink.write_port(cycle, 0x88 + hw, 0);
                continue;
            }
            if slot.wave_id < 0x80 && loaded_wave[hw_i] != slot.wave_id {
                loaded_wave[hw_i] = slot.wave_id;
                let woff =
                    usize::from(disc.wave_table).saturating_add(usize::from(slot.wave_id) * 16);
                if let Some(wave) = drv.get(woff..woff + 16) {
                    let mut buf = [0u8; 16];
                    buf.copy_from_slice(wave);
                    sink.load_wave(cycle, hw, &buf);
                }
            }
            let pitch = slot.compute_pitch(drv, disc);
            sink.write_pitch(cycle, hw, pitch);
            let v = slot.cur_vol.min(15);
            sink.write_port(cycle, 0x88 + hw, (v << 4) | v);
            if hw == 3 && slot.noise {
                snd_ctrl |= 0x80;
                sink.write_port(cycle, 0x8e, 0x18);
            }
        }
        if snd_ctrl != sink.snd_ctrl {
            sink.write_port(cycle, 0x90, snd_ctrl);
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
        // 128 KiB ROM: driver at 0x00000, data segment 0xf000 at 0x10000
        let mut rom = vec![0u8; 0x20000];
        let drv = 0x00000usize;
        let dat = 0x10000usize;

        // Place LOADER_SIG at drv + 0x0929 + `be 0c 0a 26 8b 38`
        rom[drv + 0x0929..drv + 0x0929 + LOADER_SIG.len()].copy_from_slice(LOADER_SIG);
        let p = drv + 0x0929 + LOADER_SIG.len() + 10;
        rom[p..p + 6].copy_from_slice(&[0xbe, 0x0c, 0x0a, 0x26, 0x8b, 0x38]);

        // Pitch table at drv + 0x0d14
        for n in 0..48usize {
            let off = drv + 0x0d14 + n * 2;
            rom[off..off + 2].copy_from_slice(&(1200u16 + (n as u16) * 15).to_le_bytes());
        }
        // Wave 0 at drv + 0x0dca: square wave
        rom[drv + 0x0dca..drv + 0x0dd2].fill(0x00);
        rom[drv + 0x0dd2..drv + 0x0dda].fill(0xff);
        // Attack/decay env 0 -> ptr to `[15, 0xff]`
        rom[drv + 0x142a..drv + 0x142c].copy_from_slice(&0x1450u16.to_le_bytes());
        rom[drv + 0x1450..drv + 0x1452].copy_from_slice(&[15, 0xff]);
        rom[drv + 0x14d2..drv + 0x14d4].copy_from_slice(&0x1450u16.to_le_bytes());
        // Pitch env 0 -> ptr to `0x7fff`
        rom[drv + 0x167f..drv + 0x1681].copy_from_slice(&0x16a0u16.to_le_bytes());
        rom[drv + 0x16a0..drv + 0x16a2].copy_from_slice(&0x7fffu16.to_le_bytes());

        // Song 0 far pointer at drv + 0x0a0c -> 0xf000:0x0000
        rom[drv + 0x0a0c..drv + 0x0a10].copy_from_slice(&[0x00, 0x00, 0x00, 0xf0]);
        // Song 0 header at f000:0x0000: slot 0 -> 0x0010, terminator 0xff
        rom[dat..dat + 4].copy_from_slice(&[0, 0x10, 0x00, 0xff]);
        // Sequence at f000:0x0010: vol 12 (0xdc), wave 0 (0xf6 0x00), note 24 dur 16, note 28 dur 16, end
        rom[dat + 0x10..dat + 0x18].copy_from_slice(&[0xdc, 0xf6, 0, 24, 16, 28, 16, 0xff]);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_far_slot8() {
        let rom = build_synthetic_rom();
        let disc = discover_far_slot8_psg(&rom).expect("should discover driver");
        assert_eq!(disc.songs.len(), 1);
        let wav = render_far_slot8_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let (chunks, _) = wav[44..].as_chunks::<2>();
        let peak = chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "rendered WAV should be audible, peak={peak}");
    }
}
