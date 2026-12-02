#![forbid(unsafe_code)]
//! 8-slot ADSR-envelope bytecode PSG driver discovery and bounded WAV synthesis.
//!
//! Recognizes a VBlank-driven PSG sequencer whose sequence bank, pitch table,
//! and wave-pointer table live in a dedicated linear ROM segment. Each song
//! header specifies an 8-bit channel mask (high nibble = SFX slots, low nibble
//! = BGM slots), priority byte, and per-slot stream offsets containing packed
//! `(note<<4 | len)` bytes (`0x00..=0xBF`), rests (`0xC0..=0xDF`), and
//! `0xE0..=0xFF` control opcodes (octave, ADSR parameters, wave select, pan,
//! sweep, noise, tempo multiplier, two-level loops, and end).

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Unique parser prologue:
/// `pusha; mov bp, [bx]; mov ah, es:[bp]; mov al, ah; sub al, 0xe0; jae +0x57; cmp ah, 0xc0`
const DRIVER_SIG: [u8; 16] = [
    0x60, 0x8b, 0x2f, 0x26, 0x8a, 0x66, 0x00, 0x8a, 0xc4, 0x2c, 0xe0, 0x73, 0x57, 0x80, 0xfc, 0xc0,
];

const MAX_TRACKS: usize = 128;
const MAX_OPS_PER_TICK: usize = 256;
const SILENCE_TAIL_TICKS: usize = 15;

#[derive(Debug, Clone)]
pub struct AdsrPsgTrack {
    pub index: usize,
    pub header_offset: u16,
    pub mask: u8,
    pub channels: Vec<(u8, u16)>,
    pub is_bgm: bool,
}

#[derive(Debug, Clone)]
pub struct AdsrPsgDiscovery {
    pub data_segment: u16,
    pub data_file_offset: usize,
    pub pitch_table_off: u16,
    pub wave_table_off: u16,
    pub tracks: Vec<AdsrPsgTrack>,
}

impl AdsrPsgDiscovery {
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
                let mut channels: Vec<u8> = t.channels.iter().map(|&(c, _)| c).collect();
                channels.sort_unstable();
                channels.dedup();
                DiscoveredTrack {
                    index: i,
                    name,
                    offset: self
                        .data_file_offset
                        .saturating_add(usize::from(t.header_offset)),
                    first_track: t.index as u16,
                    track_count: t.channels.len() as u16,
                    channels,
                    estimated_seconds: if t.is_bgm { 30.0 } else { 4.0 },
                    kind: kind.to_owned(),
                }
            })
            .collect()
    }
}

fn stream_has_audible_note(data: &[u8], start: u16) -> bool {
    let mut pc = usize::from(start);
    for _ in 0..64 {
        let Some(&op) = data.get(pc) else {
            return false;
        };
        if op == 0xff {
            return false;
        }
        if op < 0xc0 {
            return true;
        }
        if op < 0xe0 {
            pc += 1;
        } else {
            pc = match op {
                0xe0..=0xe7 | 0xf5 | 0xf9 | 0xfa | 0xfb | 0xfc => pc.saturating_add(1),
                0xe8 | 0xe9 | 0xeb | 0xec | 0xed | 0xef..=0xf4 | 0xf6 | 0xfd | 0xfe => {
                    pc.saturating_add(2)
                }
                0xea | 0xf7 | 0xf8 => pc.saturating_add(3),
                0xee => pc.saturating_add(4),
                _ => return false,
            };
        }
    }
    false
}

/// Discover an 8-slot ADSR-envelope bytecode PSG driver in `rom`.
pub fn discover_adsr_psg(rom: &[u8]) -> Result<AdsrPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for ADSR-PSG driver".into()));
    }

    let mut search_from = 0usize;
    while let Some(rel) = find_subslice(&rom[search_from..], &DRIVER_SIG) {
        let sig_pos = search_from + rel;
        search_from = sig_pos + 1;

        // Expect `mov si, data_seg; mov es, si; mov di, pitch_off` at sig_pos + 0x25
        let p = sig_pos + 0x25;
        if rom.get(p) != Some(&0xbe)
            || rom.get(p + 3..p + 6) != Some(&[0x8e, 0xc6, 0xbf])
        {
            continue;
        }
        let Some(data_segment) = read_u16_le(rom, p + 1) else {
            continue;
        };
        let Some(pitch_table_off) = read_u16_le(rom, p + 6) else {
            continue;
        };
        let Some(data_file_offset) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let data = &rom[data_file_offset..(data_file_offset + 0x10000).min(rom.len())];
        if data.len() < 0x900 {
            continue;
        }

        // Song pointer table at data:0x0000 up to minimum song header offset.
        let mut min_hdr = u16::MAX;
        let mut raw_ptrs = Vec::new();
        for idx in 0..MAX_TRACKS {
            if idx * 2 >= usize::from(min_hdr) {
                break;
            }
            let Some(ptr) = read_u16_le(data, idx * 2) else {
                break;
            };
            if ptr < 2 || usize::from(ptr) + 4 > data.len() {
                break;
            }
            if ptr < min_hdr {
                min_hdr = ptr;
            }
            raw_ptrs.push((idx, ptr));
        }
        if raw_ptrs.is_empty() {
            continue;
        }

        let mut tracks = Vec::new();
        for (idx, ptr) in raw_ptrs {
            if idx * 2 >= usize::from(min_hdr) {
                break;
            }
            let mask = data[usize::from(ptr)];
            if mask == 0 {
                continue;
            }
            let mut ch_pos = usize::from(ptr) + 2;
            let mut channels = Vec::new();
            let mut valid = true;
            for bit in (0..8u8).rev() {
                if (mask & (1 << bit)) != 0 {
                    let Some(seq_ptr) = read_u16_le(data, ch_pos) else {
                        valid = false;
                        break;
                    };
                    ch_pos += 2;
                    if usize::from(seq_ptr) >= data.len() {
                        valid = false;
                        break;
                    }
                    if stream_has_audible_note(data, seq_ptr) {
                        channels.push((bit & 3, seq_ptr));
                    }
                }
            }
            if valid && !channels.is_empty() {
                let is_bgm = (mask & 0x0f) != 0 && (mask & 0xf0) == 0;
                tracks.push(AdsrPsgTrack {
                    index: idx,
                    header_offset: ptr,
                    mask,
                    channels,
                    is_bgm,
                });
            }
        }

        if !tracks.is_empty() {
            return Ok(AdsrPsgDiscovery {
                data_segment,
                data_file_offset,
                pitch_table_off,
                wave_table_off: 0x0820,
                tracks,
            });
        }
    }

    Err(Error::Malformed("ADSR-PSG driver not found".into()))
}

#[derive(Default, Clone)]
struct ChannelState {
    active: bool,
    pc: u16,
    loop1_pc: u16,
    loop1_cnt: u8,
    loop2_pc: u16,
    loop2_cnt: u8,
    pitch: u16,
    dur: u8,
    tempo_mult: u8,
    oct_byte_off: u8,
    peak_vol: u8,
    key_prev: u8,
    key_cur: u8,
    env_state: u8,
    env_atk: u8,
    env_vol: u8,
    env_cnt: u8,
    env_dec: u8,
    env_rel: u8,
    vol_pan: u8,
    wave_idx: u8,
    loaded_wave: u8,
    sweep: bool,
    noise: bool,
}

/// Synthesize one discovered ADSR-PSG track to a bounded 24 kHz stereo WAV.
pub fn render_adsr_psg_track_wav(
    rom: &[u8],
    disc: &AdsrPsgDiscovery,
    track_index: usize,
    seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc
        .tracks
        .get(track_index)
        .ok_or_else(|| Error::Malformed("ADSR-PSG track index out of range".into()))?;
    let data_end = disc.data_file_offset.saturating_add(0x10000).min(rom.len());
    let data = rom
        .get(disc.data_file_offset..data_end)
        .ok_or_else(|| Error::Malformed("ADSR-PSG data segment out of bounds".into()))?;

    let max_ticks = vblank_max_ticks(seconds);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0x00);
    }
    sink.push_waves(0);

    let mut chs: [ChannelState; 4] = std::array::from_fn(|_| ChannelState::default());
    for &(hw_ch, seq_ptr) in &track.channels {
        let idx = usize::from(hw_ch & 3);
        chs[idx] = ChannelState {
            active: true,
            pc: seq_ptr,
            loop1_pc: seq_ptr,
            loop1_cnt: 0xff,
            loop2_pc: seq_ptr,
            loop2_cnt: 0xff,
            dur: 1,
            tempo_mult: 1,
            peak_vol: 0xf0,
            vol_pan: 0xff,
            wave_idx: 0,
            loaded_wave: 0xff,
            ..ChannelState::default()
        };
    }

    let mut last_pitch = [0u16; 4];
    let mut last_vol = [0u8; 4];
    let mut last_ctrl = 0x0fu8;
    let mut idle_ticks = 0usize;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        let mut any_active = false;
        let mut special_mask = 0u8;

        for (ch_idx, ch) in chs.iter_mut().enumerate() {
            if !ch.active {
                continue;
            }
            any_active = true;

            ch.dur = ch.dur.wrapping_sub(1);
            if ch.dur == 0 {
                // Parse opcodes until note/rest/end
                let mut pc = usize::from(ch.pc);
                for _ in 0..MAX_OPS_PER_TICK {
                    let Some(&op) = data.get(pc) else {
                        ch.active = false;
                        break;
                    };
                    if op < 0xc0 {
                        ch.key_cur = 0xff;
                        let note = usize::from(op >> 4);
                        let poff = usize::from(disc.pitch_table_off)
                            + usize::from(ch.oct_byte_off)
                            + note * 2;
                        ch.pitch = read_u16_le(data, poff).unwrap_or(0);
                        ch.pc = (pc + 1) as u16;
                        ch.env_state = 0;
                        ch.env_cnt = 1;
                        ch.dur = (op & 0x0f).wrapping_mul(ch.tempo_mult);
                        if ch.dur == 0 {
                            ch.dur = 1;
                        }
                        break;
                    } else if op < 0xe0 {
                        ch.key_cur = 0;
                        ch.pitch = 0;
                        ch.pc = (pc + 1) as u16;
                        ch.dur = (op & 0x0f).wrapping_mul(ch.tempo_mult);
                        if ch.dur == 0 {
                            ch.dur = 1;
                        }
                        break;
                    } else {
                        match op {
                            0xe0..=0xe7 => {
                                ch.oct_byte_off = (op & 0x0f).wrapping_mul(24);
                                pc += 1;
                            }
                            0xe8 | 0xeb | 0xec | 0xef => {
                                pc += 2;
                            }
                            0xe9 => {
                                ch.peak_vol = *data.get(pc + 1).unwrap_or(&0xf0);
                                pc += 2;
                            }
                            0xea => {
                                ch.sweep = true;
                                sink.write_port(cycle, 0x8d, *data.get(pc + 1).unwrap_or(&0));
                                sink.write_port(cycle, 0x8c, *data.get(pc + 2).unwrap_or(&0));
                                pc += 3;
                            }
                            0xed => {
                                ch.wave_idx = *data.get(pc + 1).unwrap_or(&0);
                                pc += 2;
                            }
                            0xee => {
                                pc += 4;
                            }
                            0xf0 => {
                                ch.env_atk = *data.get(pc + 1).unwrap_or(&0);
                                pc += 2;
                            }
                            0xf1 => {
                                ch.env_dec = *data.get(pc + 1).unwrap_or(&0);
                                pc += 2;
                            }
                            0xf2 => {
                                ch.env_rel = *data.get(pc + 1).unwrap_or(&0);
                                pc += 2;
                            }
                            0xf3 => {
                                ch.vol_pan = *data.get(pc + 1).unwrap_or(&0xff);
                                pc += 2;
                            }
                            0xf4 => {
                                ch.noise = true;
                                let n = *data.get(pc + 1).unwrap_or(&0) | 0x18;
                                sink.write_port(cycle, 0x8e, n);
                                pc += 2;
                            }
                            0xf5 | 0xf9 | 0xfa => {
                                pc += 1;
                            }
                            0xf6 => {
                                ch.tempo_mult = (*data.get(pc + 1).unwrap_or(&1)).max(1);
                                pc += 2;
                            }
                            0xf7 | 0xf8 => {
                                pc += 3;
                            }
                            0xfb => {
                                pc += 1;
                                ch.loop1_pc = pc as u16;
                            }
                            0xfc => {
                                pc += 1;
                                ch.loop2_pc = pc as u16;
                            }
                            0xfd => {
                                if ch.loop1_cnt == 0xff {
                                    let cnt = *data.get(pc + 1).unwrap_or(&0);
                                    if cnt != 0x7f {
                                        ch.loop1_cnt = cnt;
                                    }
                                    pc = usize::from(ch.loop1_pc);
                                } else {
                                    ch.loop1_cnt = ch.loop1_cnt.wrapping_sub(1);
                                    if ch.loop1_cnt != 0 {
                                        pc = usize::from(ch.loop1_pc);
                                    } else {
                                        ch.loop1_cnt = 0xff;
                                        pc += 2;
                                    }
                                }
                            }
                            0xfe => {
                                if ch.loop2_cnt == 0xff {
                                    let cnt = *data.get(pc + 1).unwrap_or(&0);
                                    if cnt != 0x7f {
                                        ch.loop2_cnt = cnt;
                                    }
                                    pc = usize::from(ch.loop2_pc);
                                } else {
                                    ch.loop2_cnt = ch.loop2_cnt.wrapping_sub(1);
                                    if ch.loop2_cnt != 0 {
                                        pc = usize::from(ch.loop2_pc);
                                    } else {
                                        ch.loop2_cnt = 0xff;
                                        pc += 2;
                                    }
                                }
                            }
                            0xff => {
                                ch.key_cur = 1;
                                ch.active = false;
                                break;
                            }
                            _ => {
                                pc += 1;
                            }
                        }
                    }
                }
            }

            if !ch.active {
                if last_vol[ch_idx] != 0 {
                    last_vol[ch_idx] = 0;
                    sink.write_port(cycle, 0x88 + ch_idx as u8, 0);
                }
                continue;
            }

            // Step ADSR envelope state machine
            if ch.key_cur != 0 || ch.key_cur != ch.key_prev {
                match ch.env_state {
                    0 => {
                        ch.key_prev = ch.key_cur;
                        let start = ch.env_atk & 0x0f;
                        let rate = ch.env_atk >> 4;
                        let peak = ch.peak_vol >> 4;
                        ch.env_vol = start;
                        if start < peak && rate != 0 {
                            ch.env_cnt = rate;
                            ch.env_state = 1;
                        } else {
                            if start < peak {
                                ch.env_vol = peak;
                            }
                            let sus = ch.env_dec & 0x0f;
                            let drate = ch.env_dec >> 4;
                            if sus < ch.env_vol && drate != 0 {
                                ch.env_cnt = drate;
                                ch.env_state = 3;
                            } else {
                                if sus < ch.env_vol {
                                    ch.env_vol = sus;
                                }
                                ch.env_state = 4;
                            }
                        }
                    }
                    1 | 2 => {
                        ch.env_cnt = ch.env_cnt.saturating_sub(1);
                        if ch.env_cnt == 0 {
                            let peak = ch.peak_vol >> 4;
                            ch.env_vol = ch.env_vol.saturating_add(1).min(peak);
                            if ch.env_vol >= peak {
                                let sus = ch.env_dec & 0x0f;
                                let drate = ch.env_dec >> 4;
                                if sus < ch.env_vol && drate != 0 {
                                    ch.env_cnt = drate;
                                    ch.env_state = 3;
                                } else {
                                    ch.env_vol = sus.min(ch.env_vol);
                                    ch.env_state = 4;
                                }
                            } else {
                                ch.env_cnt = (ch.env_atk >> 4).max(1);
                            }
                        }
                    }
                    3 => {
                        ch.env_cnt = ch.env_cnt.saturating_sub(1);
                        if ch.env_cnt == 0 {
                            let sus = ch.env_dec & 0x0f;
                            if ch.env_vol > sus {
                                ch.env_vol -= 1;
                            }
                            if ch.env_vol <= sus {
                                ch.env_vol = sus;
                                ch.env_state = 4;
                            } else {
                                ch.env_cnt = (ch.env_dec >> 4).max(1);
                            }
                        }
                    }
                    4 | 5 => {
                        if ch.key_cur != ch.key_prev {
                            let rel_end = ch.env_rel & 0x0f;
                            let rrate = ch.env_rel >> 4;
                            if rrate == 0 || ch.env_vol <= rel_end {
                                ch.env_vol = rel_end;
                                ch.env_state = 6;
                            } else {
                                ch.env_cnt = rrate;
                                ch.env_state = 6;
                            }
                        }
                    }
                    _ => {
                        let rel_end = ch.env_rel & 0x0f;
                        if ch.env_vol > rel_end {
                            ch.env_cnt = ch.env_cnt.saturating_sub(1);
                            if ch.env_cnt == 0 {
                                ch.env_vol = ch.env_vol.saturating_sub(1);
                                ch.env_cnt = (ch.env_rel >> 4).max(1);
                            }
                        }
                    }
                }
            }

            if ch.pitch == 0 {
                if last_vol[ch_idx] != 0 {
                    last_vol[ch_idx] = 0;
                    sink.write_port(cycle, 0x88 + ch_idx as u8, 0);
                }
            } else {
                if ch.loaded_wave != ch.wave_idx {
                    ch.loaded_wave = ch.wave_idx;
                    let wptr_off =
                        usize::from(disc.wave_table_off) + usize::from(ch.wave_idx) * 2;
                    if let Some(wptr) = read_u16_le(data, wptr_off) {
                        let wp = usize::from(wptr);
                        if let Some(slice) = data.get(wp..wp + 16) {
                            let mut wave = [0u8; 16];
                            wave.copy_from_slice(slice);
                            sink.load_wave(cycle, ch_idx as u8, &wave);
                        }
                    }
                }
                if last_pitch[ch_idx] != ch.pitch {
                    last_pitch[ch_idx] = ch.pitch;
                    sink.write_pitch(cycle, ch_idx as u8, ch.pitch);
                }
                if ch.sweep || ch.noise {
                    special_mask |= 1 << ch_idx;
                }
                let v = ch.env_vol & 0x0f;
                let lo = v.min(ch.vol_pan & 0x0f);
                let hi = v.min(ch.vol_pan >> 4);
                let vol = (hi << 4) | lo;
                if last_vol[ch_idx] != vol {
                    last_vol[ch_idx] = vol;
                    sink.write_port(cycle, 0x88 + ch_idx as u8, vol);
                }
            }
        }

        let ctrl = (special_mask << 4) | 0x0f;
        if ctrl != last_ctrl {
            last_ctrl = ctrl;
            sink.write_port(cycle, 0x90, ctrl);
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
    fn adsr_psg_discover_and_render_synthetic() {
        let mut rom = vec![0u8; 0x20000];
        // Code at 0x0060b (seg 0xE000), data seg = 0xF000 -> file offset 0x10000
        let sig = 0x0060b;
        rom[sig..sig + DRIVER_SIG.len()].copy_from_slice(&DRIVER_SIG);
        let p = sig + 0x25;
        // mov si, 0xf000; mov es, si; mov di, 0x0690
        rom[p..p + 8].copy_from_slice(&[0xbe, 0x00, 0xf0, 0x8e, 0xc6, 0xbf, 0x90, 0x06]);

        let d = 0x10000;
        // Song 0 at data:0x0010 (mask = 0x01 = BGM ch0)
        rom[d..d + 2].copy_from_slice(&0x0010u16.to_le_bytes());
        rom[d + 0x10] = 0x01;
        rom[d + 0x11] = 0x03;
        rom[d + 0x12..d + 0x14].copy_from_slice(&0x0020u16.to_le_bytes());
        // Stream at data:0x0020: oct 0 (e0), peak 0xf0 (e9 f0), atk 0x0f (f0 0f), dec 0x0f (f1 0f),
        // tempo 4 (f6 04), note 0 len 4 (04), note 2 len 4 (24), end (ff)
        rom[d + 0x20..d + 0x2d].copy_from_slice(&[
            0xe0, 0xe9, 0xf0, 0xf0, 0x0f, 0xf1, 0x0f, 0xf6, 0x04, 0x04, 0x24, 0xff, 0x00,
        ]);
        // Pitch table at data:0x0690
        rom[d + 0x690..d + 0x692].copy_from_slice(&0x0400u16.to_le_bytes());
        rom[d + 0x694..d + 0x696].copy_from_slice(&0x0500u16.to_le_bytes());
        // Wave pointer 0 at data:0x0820 -> 0x0750 (square wave)
        rom[d + 0x820..d + 0x822].copy_from_slice(&0x0750u16.to_le_bytes());
        rom[d + 0x750..d + 0x758].fill(0x00);
        rom[d + 0x758..d + 0x760].fill(0xff);

        let disc = discover_adsr_psg(&rom).expect("discover adsr_psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(disc.tracks[0].is_bgm);
        let wav = render_adsr_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
