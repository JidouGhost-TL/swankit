//! Dual 4-channel (4-BGM + 4-SFX) relative-pointer PSG sound driver discovery and synthesizer.
//!
//! Architecture:
//! - Single 64 KiB resident segment containing driver code, lookup tables (pitch, waveforms,
//!   volume envelopes, pitch envelopes, stereo pan), an SFX pointer table, a BGM pointer table,
//!   and relative-offset track headers.
//! - Each song header consists of 3-byte records `(slot_id: 1..=9, rel_off: i16)` terminated
//!   by `0x00`. Slots `1..=4` map to SFX slots `0..=3`, slots `5..=8` map to BGM slots `4..=7`,
//!   and slot `9` is an optional global tempo/control track.
//! - Track streams use `0x00..=0x5F` for notes (followed by 1-byte duration), `0x60..=0x7F` for
//!   rests (followed by 1-byte duration), and `0xEF..=0xFF` for commands (relative jump/call/ret,
//!   loop, waveform, volume/pitch envelopes, tie, transpose, detune, pan, gate, volume, noise, end).

#![forbid(unsafe_code)]

use crate::drivers::common::{find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Maximum song entries scanned per pointer table.
const MAX_SONGS_PER_TABLE: usize = 256;
/// Maximum opcodes executed per channel per VBlank tick.
const MAX_OPS_PER_TICK: usize = 256;
/// Trailing silence ticks after all channels stop.
const SILENCE_TAIL_TICKS: usize = 15;

/// Signature in the song-start routine (`dbe0`):
/// `push bx; push cx; push dx; push si; push di; push bp; push ds; mov bx, 0x17ec; mov ds, bx;`
/// `mov byte ptr [0x12b], 1; add ax, ax; cmp byte ptr [0x127], 0; je +6`
const START_SIG: &[u8] = &[
    0x53, 0x51, 0x52, 0x56, 0x57, 0x55, 0x1e, 0xbb, 0xec, 0x17, 0x8e, 0xdb, 0xc6, 0x06, 0x2b,
    0x01, 0x01, 0x03, 0xc0, 0x80, 0x3e, 0x27, 0x01, 0x00, 0x74, 0x06,
];

/// Signature for the 96-entry u16 pitch table lookup (`mov ax, cs:[bx + pitch_table]`).
const PITCH_SIG: &[u8] = &[0x02, 0x44, 0x03, 0x32, 0xe4, 0x03, 0xc0, 0x8b, 0xd8, 0x2e, 0x8b, 0x87];

/// One discovered BGM or SFX entry.
#[derive(Debug, Clone)]
pub struct Dual4Song {
    pub song_id: u16,
    pub is_sfx: bool,
    pub header_offset: u16,
    pub channels: Vec<(u8, u16)>, // (hw_ch 0..3, seq_offset)
}

/// Complete discovery result for the dual 4-channel relative-pointer PSG driver.
#[derive(Debug, Clone)]
pub struct Dual4Discovery {
    pub segment_file_offset: usize,
    pub sfx_table: u16,
    pub bgm_table: u16,
    pub pitch_table: u16,
    pub pitch_env_table: u16,
    pub wave_table: u16,
    pub vol_env_table: u16,
    pub pan_table: u16,
    pub songs: Vec<Dual4Song>,
}

impl Dual4Discovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, song)| {
                let mut hw_ch: Vec<u8> = song.channels.iter().map(|&(c, _)| c & 3).collect();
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

/// True when a sequence stream stops (`0xFE`/`0xFF`) immediately without playing any note.
fn is_immediate_stop_stub(seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    for _ in 0..16 {
        let Some(&b) = seg.get(pos) else {
            return true;
        };
        if b < 0x60 {
            return false; // note!
        }
        if b < 0x80 {
            pos = pos.saturating_add(2); // rest + dur
            continue;
        }
        match b {
            0xef | 0xf4 | 0xf5 | 0xf6 | 0xf7 | 0xf9 | 0xfa | 0xfb | 0xfc | 0xfd => {
                pos = pos.saturating_add(2);
            }
            0xf0 | 0xf1 => return false,
            0xf2 | 0xf3 | 0xf8 => pos = pos.saturating_add(1),
            0xfe | 0xff => return true,
            _ => return true,
        }
    }
    false
}

fn scan_pointer_table(
    seg: &[u8],
    table_off: u16,
    is_sfx_table: bool,
    out: &mut Vec<Dual4Song>,
) {
    let base = usize::from(table_off);
    let mut min_hdr = usize::MAX;
    for idx in 0..MAX_SONGS_PER_TABLE {
        let ptr_pos = base.saturating_add(idx * 2);
        if ptr_pos.saturating_add(2) > seg.len() || ptr_pos >= min_hdr {
            break;
        }
        let Some(hdr_off) = read_u16_le(seg, ptr_pos) else {
            break;
        };
        let hdr_pos = usize::from(hdr_off);
        if hdr_pos < base.saturating_add(2) || hdr_pos >= seg.len() {
            break;
        }
        if hdr_pos < min_hdr {
            min_hdr = hdr_pos;
        }

        let mut p = hdr_pos;
        let mut channels = Vec::new();
        let mut has_bgm_slots = false;
        let mut valid = true;
        for _ in 0..10 {
            let Some(&slot_id) = seg.get(p) else {
                valid = false;
                break;
            };
            if slot_id == 0 {
                break;
            }
            if slot_id > 9 {
                valid = false;
                break;
            }
            let Some(rel_raw) = read_u16_le(seg, p.saturating_add(1)) else {
                valid = false;
                break;
            };
            let seq_off = (p as u16)
                .wrapping_add(3)
                .wrapping_add(rel_raw);
            if usize::from(seq_off) >= seg.len() {
                valid = false;
                break;
            }
            if (1..=4).contains(&slot_id) {
                channels.push((slot_id - 1, seq_off));
            } else if (5..=8).contains(&slot_id) {
                has_bgm_slots = true;
                channels.push((slot_id - 5, seq_off));
            }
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
        let is_sfx = is_sfx_table || (!has_bgm_slots && channels.len() <= 2);
        out.push(Dual4Song {
            song_id: idx as u16,
            is_sfx,
            header_offset: hdr_off,
            channels,
        });
    }
}

/// Discover the dual 4-channel relative-pointer PSG driver in `rom`.
pub fn discover_dual4_psg(rom: &[u8]) -> Result<Dual4Discovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for dual 4-channel PSG".into(),
        ));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], START_SIG) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        let after = match_pos + START_SIG.len();
        // Expect `8d 3e <sfx_lo> <sfx_hi> eb 04 8d 3e <bgm_lo> <bgm_hi>`
        if rom.get(after..after + 2) != Some(&[0x8d, 0x3e])
            || rom.get(after + 4..after + 8) != Some(&[0xeb, 0x04, 0x8d, 0x3e])
        {
            continue;
        }
        let Some(sfx_table) = read_u16_le(rom, after + 2) else {
            continue;
        };
        let Some(bgm_table) = read_u16_le(rom, after + 8) else {
            continue;
        };

        let seg_off = match_pos & !0xffffusize;
        let seg_end = seg_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_off..seg_end];

        let pitch_table = find_subslice(seg, PITCH_SIG)
            .and_then(|p| read_u16_le(seg, p + PITCH_SIG.len()))
            .unwrap_or(0xe081);

        let mut songs = Vec::new();
        scan_pointer_table(seg, bgm_table, false, &mut songs);
        scan_pointer_table(seg, sfx_table, true, &mut songs);
        if songs.is_empty() {
            continue;
        }

        return Ok(Dual4Discovery {
            segment_file_offset: seg_off,
            sfx_table,
            bgm_table,
            pitch_table,
            pitch_env_table: 0x0030,
            wave_table: 0x00af,
            vol_env_table: 0x014f,
            pan_table: 0x020a,
            songs,
        });
    }

    Err(Error::Malformed("dual 4-channel PSG driver not found".into()))
}

#[derive(Clone)]
struct ChanState {
    active: bool,
    hw_ch: u8,
    seq_ptr: u16,
    ret_addr: u16,
    loop_addr: u16,
    loop_cnt: u16,
    dur: u8,
    gate_cut: u8,
    transpose: i8,
    detune: i16,
    base_vol: u8,
    cur_vol: u8,
    pan: u8,
    noise_mode: u8,
    tie: bool,
    muted: bool,
    wave_ptr: u16,
    vol_env_start: u16,
    vol_env_ptr: u16,
    vol_env_cnt: u8,
    pitch_env_start: u16,
    pitch_env_ptr: u16,
    pitch_env_cnt: u8,
    base_pitch: u16,
    pitch_mod: i16,
    dirty_wave: bool,
    dirty_noise: bool,
    dirty_pitch: bool,
    dirty_vol: bool,
}

impl ChanState {
    fn new(hw_ch: u8, seq_ptr: u16, wave_table: u16) -> Self {
        Self {
            active: true,
            hw_ch: hw_ch & 3,
            seq_ptr,
            ret_addr: seq_ptr,
            loop_addr: seq_ptr,
            loop_cnt: 0,
            dur: 0,
            gate_cut: 0,
            transpose: 0,
            detune: 0,
            base_vol: 12,
            cur_vol: 0,
            pan: 0,
            noise_mode: 0,
            tie: false,
            muted: false,
            wave_ptr: wave_table,
            vol_env_start: 0,
            vol_env_ptr: 0,
            vol_env_cnt: 0,
            pitch_env_start: 0,
            pitch_env_ptr: 0,
            pitch_env_cnt: 0,
            base_pitch: 0,
            pitch_mod: 0,
            dirty_wave: true,
            dirty_noise: false,
            dirty_pitch: false,
            dirty_vol: false,
        }
    }

    fn fetch_events(&mut self, seg: &[u8], disc: &Dual4Discovery) {
        for _ in 0..MAX_OPS_PER_TICK {
            if !self.active {
                break;
            }
            let pos = usize::from(self.seq_ptr);
            let Some(&b) = seg.get(pos) else {
                self.active = false;
                self.cur_vol = 0;
                self.dirty_vol = true;
                break;
            };
            self.seq_ptr = self.seq_ptr.wrapping_add(1);

            if b <= 0x7f {
                let dur = seg.get(usize::from(self.seq_ptr)).copied().unwrap_or(1);
                self.seq_ptr = self.seq_ptr.wrapping_add(1);
                self.dur = dur;
                if b > 0x5f {
                    // Rest
                    self.cur_vol = 0;
                    self.dirty_vol = true;
                    self.muted = true;
                } else {
                    let note = b.wrapping_add(self.transpose as u8);
                    let poff = usize::from(disc.pitch_table).saturating_add(usize::from(note) * 2);
                    let raw_p = read_u16_le(seg, poff).unwrap_or(0);
                    self.base_pitch = raw_p.wrapping_add(self.detune as u16);
                    self.dirty_pitch = true;
                    self.dirty_vol = true;
                    if !self.tie {
                        self.muted = false;
                        self.vol_env_ptr = self.vol_env_start;
                        self.vol_env_cnt = 0;
                        self.pitch_env_ptr = self.pitch_env_start;
                        self.pitch_env_cnt = 0;
                        self.pitch_mod = 0;
                        if self.vol_env_start == 0 {
                            self.cur_vol = self.base_vol;
                        }
                    }
                    self.tie = false;
                    if seg.get(usize::from(self.seq_ptr)).copied() == Some(0xf8) {
                        self.tie = true;
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                }
                break;
            }

            // Commands 0xEF..0xFF
            let arg_pos = usize::from(self.seq_ptr);
            match b {
                0xef => {
                    self.noise_mode = seg.get(arg_pos).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    self.dirty_noise = true;
                }
                0xf0 => {
                    let rel = read_u16_le(seg, arg_pos).unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(2).wrapping_add(rel);
                }
                0xf1 => {
                    let rel = read_u16_le(seg, arg_pos).unwrap_or(0);
                    let ret = self.seq_ptr.wrapping_add(2);
                    self.ret_addr = ret;
                    self.seq_ptr = ret.wrapping_add(rel);
                }
                0xf2 => {
                    self.seq_ptr = self.ret_addr;
                }
                0xf3 => {
                    self.loop_addr = self.seq_ptr;
                }
                0xf4 => {
                    let count = seg.get(arg_pos).copied().unwrap_or(1);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    if self.loop_cnt == 0 {
                        self.loop_cnt = u16::from(count);
                    }
                    self.loop_cnt = self.loop_cnt.saturating_sub(1);
                    if self.loop_cnt != 0 {
                        self.seq_ptr = self.loop_addr;
                    }
                }
                0xf5 => {
                    let idx = seg.get(arg_pos).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    let off = usize::from(disc.pitch_env_table)
                        .saturating_add(usize::from(idx) * 2);
                    if let Some(rel) = read_u16_le(seg, off) {
                        self.pitch_env_start = (off as u16).wrapping_add(2).wrapping_add(rel);
                    }
                    self.dirty_wave = true;
                }
                0xf6 => {
                    let idx = seg.get(arg_pos).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    self.wave_ptr = disc.wave_table.wrapping_add(u16::from(idx) * 16);
                    self.dirty_wave = true;
                }
                0xf7 => {
                    let idx = seg.get(arg_pos).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    let off = usize::from(disc.vol_env_table)
                        .saturating_add(usize::from(idx) * 2);
                    if let Some(rel) = read_u16_le(seg, off) {
                        self.vol_env_start = (off as u16).wrapping_add(2).wrapping_add(rel);
                    }
                }
                0xf8 => {
                    self.tie = true;
                }
                0xf9 => {
                    let t = seg.get(arg_pos).copied().unwrap_or(0) as i8;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    if t == 0 {
                        self.transpose = 0;
                    } else {
                        self.transpose = self.transpose.wrapping_add(t);
                    }
                }
                0xfa => {
                    let d = seg.get(arg_pos).copied().unwrap_or(0) as i8;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    self.detune = i16::from(d);
                }
                0xfb => {
                    let p_idx = seg.get(arg_pos).copied().unwrap_or(0) as i8;
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    let off = disc.pan_table.wrapping_add(p_idx as i16 as u16);
                    if let Some(&pan) = seg.get(usize::from(off)) {
                        self.pan = pan;
                    }
                    self.dirty_vol = true;
                }
                0xfc => {
                    self.gate_cut = seg.get(arg_pos).copied().unwrap_or(0);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                0xfd => {
                    self.base_vol = seg.get(arg_pos).copied().unwrap_or(12).min(15);
                    self.seq_ptr = self.seq_ptr.wrapping_add(1);
                }
                _ => {
                    // 0xFE / 0xFF or unknown: stop channel
                    self.active = false;
                    self.base_vol = 0;
                    self.cur_vol = 0;
                    self.dirty_vol = true;
                    break;
                }
            }
        }
    }

    fn update_envelopes(&mut self, seg: &[u8]) {
        if self.gate_cut == self.dur && !self.tie {
            self.cur_vol = 0;
            self.dirty_vol = true;
            self.muted = true;
        } else if !self.muted {
            // Volume envelope
            if self.vol_env_ptr != 0 {
                if self.vol_env_cnt != 0 {
                    self.vol_env_cnt -= 1;
                } else if let Some(&cnt) = seg.get(usize::from(self.vol_env_ptr)) {
                    if cnt != 0 {
                        let atten = seg
                            .get(usize::from(self.vol_env_ptr.wrapping_add(1)))
                            .copied()
                            .unwrap_or(0);
                        self.vol_env_cnt = cnt;
                        self.cur_vol = self.base_vol.saturating_sub(atten);
                        self.dirty_vol = true;
                        self.vol_env_ptr = self.vol_env_ptr.wrapping_add(2);
                    }
                }
            } else {
                self.cur_vol = self.base_vol;
            }

            // Pitch envelope
            if self.pitch_env_ptr != 0 {
                if self.pitch_env_cnt != 0 {
                    self.pitch_env_cnt -= 1;
                } else {
                    for _ in 0..8 {
                        let p = usize::from(self.pitch_env_ptr);
                        let Some(&cmd) = seg.get(p) else {
                            break;
                        };
                        if cmd == 0 {
                            self.dirty_pitch = true;
                            break;
                        }
                        let val = read_u16_le(seg, p + 1).unwrap_or(0);
                        if cmd == 0xf0 {
                            self.pitch_env_ptr =
                                self.pitch_env_ptr.wrapping_add(3).wrapping_add(val);
                        } else {
                            self.pitch_env_cnt = cmd;
                            self.pitch_mod = val as i16;
                            self.pitch_env_ptr = self.pitch_env_ptr.wrapping_add(3);
                            self.dirty_pitch = true;
                            break;
                        }
                    }
                }
            }
        }
        self.dur = self.dur.saturating_sub(1);
    }

    fn flush_hw(&mut self, seg: &[u8], sink: &mut PsgEventSink, cycle: u64) {
        if self.dirty_noise {
            self.dirty_noise = false;
            if self.hw_ch == 3 {
                if self.noise_mode == 0 {
                    let ctrl = sink.snd_ctrl & 0x7f;
                    sink.write_port(cycle, 0x90, ctrl);
                } else {
                    let ctrl = sink.snd_ctrl | 0x80;
                    sink.write_port(cycle, 0x90, ctrl);
                    sink.write_port(cycle, 0x8e, self.noise_mode.wrapping_sub(1) | 0x30);
                }
            }
        }
        if self.dirty_wave {
            self.dirty_wave = false;
            let wp = usize::from(self.wave_ptr);
            if let Some(wave) = seg.get(wp..wp + 16) {
                let mut buf = [0u8; 16];
                buf.copy_from_slice(wave);
                sink.load_wave(cycle, self.hw_ch, &buf);
            }
        }
        if self.dirty_pitch {
            self.dirty_pitch = false;
            let p = self.base_pitch.wrapping_add(self.pitch_mod as u16);
            sink.write_pitch(cycle, self.hw_ch, p);
        }
        if self.dirty_vol {
            self.dirty_vol = false;
            let v = self.cur_vol.min(15);
            let r_att = self.pan & 0x0f;
            let l_att = (self.pan >> 4) & 0x0f;
            let r = v.saturating_sub(r_att);
            let l = v.saturating_sub(l_att);
            sink.write_port(cycle, 0x88 + self.hw_ch, (l << 4) | r);
        }
    }
}

/// Synthesize one discovered dual 4-channel PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_dual4_track_wav(
    rom: &[u8],
    disc: &Dual4Discovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let seg_end = disc.segment_file_offset.saturating_add(0x10000).min(rom.len());
    let seg = rom
        .get(disc.segment_file_offset..seg_end)
        .ok_or_else(|| Error::Malformed("dual 4-channel PSG segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.push_waves(0);
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
        sink.write_pitch(0, ch, 0);
    }

    let mut chans: Vec<ChanState> = song
        .channels
        .iter()
        .map(|&(hw_ch, seq_off)| ChanState::new(hw_ch, seq_off, disc.wave_table))
        .collect();

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;
    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        for ch in &mut chans {
            if !ch.active {
                continue;
            }
            if ch.dur == 0 {
                ch.fetch_events(seg, disc);
            }
            if ch.active {
                ch.update_envelopes(seg);
            }
            ch.flush_hw(seg, &mut sink, cycle);
        }
        simulated_ticks = tick + 1;
        if chans.iter().all(|c| !c.active) {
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
        // Place START_SIG at 0xdbe0 + sfx_table=0x021a, bgm_table=0x031f
        rom[0xdbe0..0xdbe0 + START_SIG.len()].copy_from_slice(START_SIG);
        let p = 0xdbe0 + START_SIG.len();
        rom[p..p + 10].copy_from_slice(&[0x8d, 0x3e, 0x1a, 0x02, 0xeb, 0x04, 0x8d, 0x3e, 0x1f, 0x03]);

        // Place PITCH_SIG at 0xe030 -> pitch_table = 0xe081
        rom[0xe030..0xe030 + PITCH_SIG.len()].copy_from_slice(PITCH_SIG);
        rom[0xe030 + PITCH_SIG.len()..0xe030 + PITCH_SIG.len() + 2]
            .copy_from_slice(&0xe081u16.to_le_bytes());

        // Pitch table at 0xe081
        for n in 0..48u16 {
            let off = 0xe081 + usize::from(n) * 2;
            rom[off..off + 2].copy_from_slice(&(1200u16 + n * 15).to_le_bytes());
        }
        // Wave 0 at 0x00af: square wave
        rom[0x00af..0x00b7].fill(0x00);
        rom[0x00b7..0x00bf].fill(0xff);

        // BGM table at 0x031f -> header at 0x0400
        rom[0x031f..0x0321].copy_from_slice(&0x0400u16.to_le_bytes());
        // Header at 0x0400: slot 5 (Ch0), rel_off = +1 -> 0x0404, terminator 0x00
        rom[0x0400..0x0404].copy_from_slice(&[5, 0x01, 0x00, 0x00]);
        // Sequence at 0x0404: vol 12, wave 0, note 24 dur 16, note 28 dur 16, end
        rom[0x0404..0x040d].copy_from_slice(&[0xfd, 12, 0xf6, 0, 24, 16, 28, 16, 0xff]);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_dual4() {
        let rom = build_synthetic_rom();
        let disc = discover_dual4_psg(&rom).expect("should discover driver");
        assert_eq!(disc.songs.len(), 1);
        let wav = render_dual4_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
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
