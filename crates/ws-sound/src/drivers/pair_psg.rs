//! 2-byte-pair 4-channel envelope PSG sound driver (VBlank ticked).
//!
//! Architecture:
//! - 4 PSG channels configured via a 4x5-byte channel descriptor table
//!   `(ram_struct: u16, vol_port: u8, wave_ram: u16)` in a linear ROM data segment.
//! - Song table: array of 8-byte entries (`4 x u16` channel stream pointers).
//! - Each channel stream begins with a 1-byte instrument index `inst` followed by
//!   2-byte cells `(note: u8, dur: u8)`:
//!   - `(0x00, 0x00)`: end of channel stream; when all 4 channels reach end, the
//!     song restarts from the beginning of each stream.
//!   - `note == 0x01`: rest for `dur` ticks (volume decays by 2 per nibble/tick).
//!   - `note == 0x02`: extended rest for `(((dur - 1) << 8) | 0xFE) + 1` ticks.
//!   - `note >= 0x03`: trigger note at `pitch_tbl[note - 0x58]` for `dur` ticks
//!     using the channel's 80-byte looping volume envelope table.
//! - Instrument table: 6-byte records `(wave_ptr: u16, env_start: u16, env_loop: u16)`
//!   with `env_end = env_start + 0x50`. Any channel with `inst >= 13` enables Ch4
//!   LFSR noise mode (`SND_CTRL |= 0x80`).

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Song-start prologue signature:
/// `push ds; push es; push bx; add ax,ax (x3); add ax, <song_tbl:u16>`.
const START_PREFIX_SIG: [u8; 10] = [0x1e, 0x06, 0x53, 0x03, 0xc0, 0x03, 0xc0, 0x03, 0xc0, 0x05];

/// Instrument-table multiply signature inside song-start:
/// `mov cl, 6; mul cl; add ax, <inst_tbl:u16>`.
const INST_TBL_SIG: [u8; 5] = [0xb1, 0x06, 0xf6, 0xe1, 0x05];

/// Pitch-table lookup signature inside VBlank tick:
/// `sub al, 0x58; add ax, ax; add ax, <pitch_tbl:u16>`.
const PITCH_TBL_SIG: [u8; 5] = [0x2c, 0x58, 0x03, 0xc0, 0x05];

/// Maximum songs scanned in the song table.
const MAX_SONGS: usize = 64;
/// Maximum note-rest loops per tick (guards against empty streams).
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Silence tail in VBlank ticks after all channels finish (if non-looping).
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered 4-channel song in a 2-byte-pair envelope PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairPsgSong {
    pub index: usize,
    pub header_offset: usize,
    /// Per-slot `(hw_ch 0..3, stream_start_within_ds)`.
    pub streams: [(u8, u16); 4],
}

/// Complete discovery result for a 2-byte-pair envelope PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairPsgDiscovery {
    pub segment_file_offset: usize,
    pub data_segment: u16,
    pub song_tbl_ds: u16,
    pub pitch_tbl_ds: u16,
    pub inst_tbl_ds: u16,
    pub songs: Vec<PairPsgSong>,
}

impl PairPsgDiscovery {
    /// Convert discovered songs into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.songs.len());
        for (idx, s) in self.songs.iter().enumerate() {
            let mut chs: Vec<u8> = s.streams.iter().map(|&(c, _)| c).collect();
            chs.sort_unstable();
            chs.dedup();
            out.push(DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: s.header_offset,
                first_track: s.index as u16,
                track_count: chs.len() as u16,
                channels: chs,
                estimated_seconds: 30.0,
                kind: "bgm".to_owned(),
            });
        }
        out
    }
}

/// True when a stream has no playable note cells before `(0, 0)` end marker.
fn is_empty_pair_stream(ds: &[u8], stream_start: u16) -> bool {
    let mut pos = usize::from(stream_start).saturating_add(1);
    for _ in 0..16 {
        let Some(cell) = read_u16_le(ds, pos) else {
            return true;
        };
        if cell == 0 {
            return true;
        }
        let note = cell as u8;
        if note >= 3 {
            return false;
        }
        pos = pos.saturating_add(2);
    }
    false
}

/// Discover a 2-byte-pair 4-channel envelope PSG sound driver in `rom`.
pub fn discover_pair_psg(rom: &[u8]) -> Option<PairPsgDiscovery> {
    if rom.len() < 0x10000 {
        return None;
    }

    let mut search = 0usize;
    while let Some(rel) = find_subslice(&rom[search..], &START_PREFIX_SIG) {
        let pos = search + rel;
        search = pos + 1;

        if pos + 22 > rom.len() {
            break;
        }
        // Expect: `mov si, ax (8b f0); mov bx, <ch_tbl:u16> (bb ..); mov ax, <ds:u16> (b8 ..); mov ds, ax (8e d8)`
        if rom[pos + 12..pos + 15] != [0x8b, 0xf0, 0xbb]
            || rom[pos + 17] != 0xb8
            || rom[pos + 20..pos + 22] != [0x8e, 0xd8]
        {
            continue;
        }

        let Some(song_tbl_ds) = read_u16_le(rom, pos + 10) else {
            continue;
        };
        let Some(ch_tbl_ds) = read_u16_le(rom, pos + 15) else {
            continue;
        };
        let Some(data_segment) = read_u16_le(rom, pos + 18) else {
            continue;
        };

        let Some(ds_file_off) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let ds_end = ds_file_off.saturating_add(0x10000).min(rom.len());
        let ds = &rom[ds_file_off..ds_end];

        // Find instrument table reference within +0x30..+0x80 of song start.
        let i_win_end = pos.saturating_add(0x90).min(rom.len());
        let Some(i_rel) = find_subslice(&rom[pos..i_win_end], &INST_TBL_SIG) else {
            continue;
        };
        let Some(inst_tbl_ds) = read_u16_le(rom, pos + i_rel + INST_TBL_SIG.len()) else {
            continue;
        };

        // Find pitch table reference within +0x100..+0x300 of song start.
        let p_win_start = pos.saturating_add(0x100);
        let p_win_end = pos.saturating_add(0x300).min(rom.len());
        if p_win_start >= p_win_end {
            continue;
        }
        let Some(p_rel) = find_subslice(&rom[p_win_start..p_win_end], &PITCH_TBL_SIG) else {
            continue;
        };
        let Some(pitch_tbl_ds) = read_u16_le(rom, p_win_start + p_rel + PITCH_TBL_SIG.len()) else {
            continue;
        };

        // Parse 4x5-byte channel descriptors at `ch_tbl_ds`.
        let ch_off = usize::from(ch_tbl_ds);
        if ch_off + 20 > ds.len() {
            continue;
        }
        let mut hw_chs = [0u8; 4];
        let mut ch_valid = true;
        for c in 0..4 {
            let port = ds[ch_off + c * 5 + 2];
            if !(0x88..=0x8b).contains(&port) {
                ch_valid = false;
                break;
            }
            hw_chs[c] = port - 0x88;
        }
        if !ch_valid {
            continue;
        }

        // Validate pitch table (64 entries, monotonically increasing in first 48 notes).
        let p_off = usize::from(pitch_tbl_ds);
        if p_off + 64 * 2 > ds.len() {
            continue;
        }
        let Some(p0) = read_u16_le(ds, p_off) else {
            continue;
        };
        let Some(p48) = read_u16_le(ds, p_off + 48 * 2) else {
            continue;
        };
        if p0 >= p48 || p48 > 0x07ff {
            continue;
        }

        // Scan 8-byte song entries starting at `song_tbl_ds`, bounded by `pitch_tbl_ds`.
        let s_off = usize::from(song_tbl_ds);
        let s_limit = usize::from(pitch_tbl_ds).min(ds.len());
        let mut songs = Vec::new();
        for idx in 0..MAX_SONGS {
            let entry_off = s_off.saturating_add(idx * 8);
            if entry_off + 8 > s_limit {
                break;
            }
            let mut streams = [(0u8, 0u16); 4];
            let mut ok = true;
            for c in 0..4 {
                let Some(ptr) = read_u16_le(ds, entry_off + c * 2) else {
                    ok = false;
                    break;
                };
                let pu = usize::from(ptr);
                // Stream pointers must point into data segment after instrument table and
                // have a valid instrument index byte (`0..=24`).
                if pu < usize::from(inst_tbl_ds) || pu + 3 > ds.len() {
                    ok = false;
                    break;
                }
                let inst = ds[pu];
                if inst > 24 {
                    ok = false;
                    break;
                }
                let inst_rec = usize::from(inst_tbl_ds).saturating_add(usize::from(inst) * 6);
                let Some(wptr) = read_u16_le(ds, inst_rec) else {
                    ok = false;
                    break;
                };
                if usize::from(wptr) + 16 > ds.len() {
                    ok = false;
                    break;
                }
                streams[c] = (hw_chs[c], ptr);
            }
            if !ok {
                break;
            }
            if streams
                .iter()
                .all(|&(_, ptr)| is_empty_pair_stream(ds, ptr))
            {
                continue;
            }
            songs.push(PairPsgSong {
                index: idx,
                header_offset: ds_file_off.saturating_add(entry_off),
                streams,
            });
        }

        if songs.is_empty() {
            continue;
        }

        return Some(PairPsgDiscovery {
            segment_file_offset: ds_file_off,
            data_segment,
            song_tbl_ds,
            pitch_tbl_ds,
            inst_tbl_ds,
            songs,
        });
    }

    None
}

#[derive(Default, Clone)]
struct PairChan {
    start_pc: u16,
    pc: u16,
    wait: u16,
    env_start: u16,
    env_ptr: u16,
    env_loop: u16,
    env_end: u16,
    pitch: u16,
    vol: u8,
}

/// Synthesize a discovered 2-byte-pair envelope PSG song into a 16-bit stereo 24 kHz WAV.
pub fn render_pair_psg_track_wav(
    rom: &[u8],
    disc: &PairPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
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
        .ok_or_else(|| Error::Malformed("pair-psg data segment out of bounds".into()))?;

    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x88, 0x00);
    sink.write_port(0, 0x89, 0x00);
    sink.write_port(0, 0x8a, 0x00);
    sink.write_port(0, 0x8b, 0x00);

    // Initialize 4 hardware channels (ordered 0..=3 by hardware channel).
    let mut chans: [PairChan; 4] = core::array::from_fn(|_| PairChan::default());
    let mut noise_enabled = false;

    for &(hw_ch, stream_ptr) in &song.streams {
        let ch = usize::from(hw_ch & 3);
        let inst = ds.get(usize::from(stream_ptr)).copied().unwrap_or(0);
        if inst >= 13 {
            noise_enabled = true;
        }
        let rec = usize::from(disc.inst_tbl_ds).saturating_add(usize::from(inst) * 6);
        let wave_ptr = read_u16_le(ds, rec).unwrap_or(0);
        let env_start = read_u16_le(ds, rec + 2).unwrap_or(0);
        let env_loop = read_u16_le(ds, rec + 4).unwrap_or(env_start);

        if let Some(wslice) = ds.get(usize::from(wave_ptr)..usize::from(wave_ptr) + 16) {
            let mut wave = [0u8; 16];
            wave.copy_from_slice(wslice);
            sink.load_wave(0, ch as u8, &wave);
        }

        let seq_start = stream_ptr.wrapping_add(1);
        chans[ch] = PairChan {
            start_pc: seq_start,
            pc: seq_start,
            wait: 0,
            env_start,
            env_ptr: env_start,
            env_loop,
            env_end: env_start.wrapping_add(0x50),
            pitch: 0,
            vol: 0,
        };
    }

    if noise_enabled {
        sink.write_port(0, 0x90, 0x8f);
        sink.write_port(0, 0x8e, 0x1b);
        sink.write_port(0, 0x8e, 0x13);
    }
    sink.push_waves(0);

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0u32;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        let mut restarts = 0usize;
        while restarts < MAX_COMMANDS_PER_TICK {
            restarts += 1;
            let mut active_count = 4u8;

            for (ch, st) in chans.iter_mut().enumerate() {
                let hw_ch = ch as u8;
                if st.start_pc == 0 {
                    active_count = active_count.saturating_sub(1);
                    continue;
                }

                let mut decay_vol = false;
                if st.wait == 0 {
                    if st.pc == 0 {
                        active_count = active_count.saturating_sub(1);
                        st.env_ptr = 0;
                        decay_vol = true;
                    } else {
                        let cell = read_u16_le(ds, usize::from(st.pc)).unwrap_or(0);
                        st.pc = st.pc.wrapping_add(2);
                        if cell == 0 {
                            st.pc = 0;
                            st.env_ptr = 0;
                            decay_vol = true;
                        } else {
                            let note = cell as u8;
                            let dur = (cell >> 8) as u8;
                            if note < 3 {
                                st.wait = if note == 1 {
                                    u16::from(dur.wrapping_sub(1))
                                } else {
                                    (u16::from(dur.wrapping_sub(1)) << 8) | 0x00fe
                                };
                                st.env_ptr = 0;
                                decay_vol = true;
                            } else {
                                let p_idx = usize::from(note.wrapping_sub(0x58)).min(63);
                                let p_off =
                                    usize::from(disc.pitch_tbl_ds).saturating_add(p_idx * 2);
                                st.pitch = read_u16_le(ds, p_off).unwrap_or(0) & 0x07ff;
                                st.wait = u16::from(dur.wrapping_sub(1));

                                let mut ep = st.env_start;
                                let first_env = ds.get(usize::from(ep)).copied().unwrap_or(0);
                                let soft_retrig = if (first_env & 0x0f) == 0 {
                                    st.vol >= 0x50
                                } else if (first_env & 0xf0) == 0 {
                                    st.vol >= 0x05
                                } else {
                                    st.vol >= 0x55
                                };
                                if soft_retrig {
                                    ep = ep.wrapping_add(3);
                                }
                                st.env_ptr = ep;
                                if hw_ch == 3 && noise_enabled {
                                    let delta = ep.wrapping_sub(st.env_start) as u8;
                                    let tap = 8u8.saturating_sub(delta);
                                    sink.write_port(cycle, 0x8e, tap | 0x18);
                                }
                            }
                        }
                    }
                } else {
                    st.wait = st.wait.wrapping_sub(1);
                    if st.env_ptr == 0 {
                        decay_vol = true;
                    }
                }

                let next_vol = if !decay_vol && st.env_ptr != 0 {
                    let mut ep = st.env_ptr;
                    if ep >= st.env_end {
                        ep = st.env_loop;
                    }
                    let v = ds.get(usize::from(ep)).copied().unwrap_or(0);
                    st.env_ptr = ep.wrapping_add(1);
                    v
                } else {
                    let lo = (st.vol & 0x0f).saturating_sub(2);
                    let hi = (st.vol >> 4).saturating_sub(2);
                    (hi << 4) | lo
                };

                st.vol = next_vol;
                sink.write_port(cycle, 0x88 + hw_ch, next_vol);
                sink.write_pitch(cycle, hw_ch, st.pitch);
            }

            if active_count != 0 {
                idle_ticks = 0;
                break;
            }

            // All 4 channels finished: restart looping streams if any have data.
            let mut any_restarted = false;
            for st in &mut chans {
                st.pc = st.start_pc;
                st.env_ptr = 0;
                if st.start_pc != 0 && read_u16_le(ds, usize::from(st.start_pc)).unwrap_or(0) != 0 {
                    any_restarted = true;
                }
            }
            if !any_restarted {
                idle_ticks += 1;
                break;
            }
        }

        if idle_ticks >= SILENCE_TAIL_TICKS {
            break;
        }
    }

    let total_cycles = (simulated_ticks as u64)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("pair-psg cycle count overflow".into()))?;
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::common::DEFAULT_SQUARE_WAVE;

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let code = 0x00000usize;
        let data = 0x10000usize; // linear segment 0xF000

        // Song start signature at code+0x0100
        let p = code + 0x0100;
        rom[p..p + 10].copy_from_slice(&START_PREFIX_SIG);
        rom[p + 10..p + 12].copy_from_slice(&0x0120u16.to_le_bytes()); // song_tbl
        rom[p + 12..p + 15].copy_from_slice(&[0x8b, 0xf0, 0xbb]);
        rom[p + 15..p + 17].copy_from_slice(&0x0100u16.to_le_bytes()); // ch_tbl
        rom[p + 17] = 0xb8;
        rom[p + 18..p + 20].copy_from_slice(&0xf000u16.to_le_bytes()); // data_seg
        rom[p + 20..p + 22].copy_from_slice(&[0x8e, 0xd8]);

        // Instrument table ref at p+0x50
        rom[p + 0x50..p + 0x55].copy_from_slice(&INST_TBL_SIG);
        rom[p + 0x55..p + 0x57].copy_from_slice(&0x0240u16.to_le_bytes());

        // Pitch table ref at p+0x150
        rom[p + 0x150..p + 0x155].copy_from_slice(&PITCH_TBL_SIG);
        rom[p + 0x155..p + 0x157].copy_from_slice(&0x0140u16.to_le_bytes());

        // Channel descriptors at data+0x0100 (4 x 5 bytes)
        for c in 0..4u8 {
            let off = data + 0x0100 + usize::from(c) * 5;
            rom[off..off + 2].copy_from_slice(&(0x0130u16 + u16::from(c) * 0x10).to_le_bytes());
            rom[off + 2] = 0x88 + c;
            rom[off + 3..off + 5].copy_from_slice(&(0x00c0u16 + u16::from(c) * 0x10).to_le_bytes());
        }

        // Pitch table at data+0x0140 (64 u16 entries)
        for i in 0..64u16 {
            let pitch = 0x0200 + i * 0x14;
            rom[data + 0x0140 + usize::from(i) * 2..data + 0x0140 + usize::from(i) * 2 + 2]
                .copy_from_slice(&pitch.to_le_bytes());
        }

        // Instrument 0 at data+0x0240: wave=0x0260, env_start=0x0270, env_loop=0x0274
        rom[data + 0x0240..data + 0x0242].copy_from_slice(&0x0260u16.to_le_bytes());
        rom[data + 0x0242..data + 0x0244].copy_from_slice(&0x0270u16.to_le_bytes());
        rom[data + 0x0244..data + 0x0246].copy_from_slice(&0x0274u16.to_le_bytes());
        rom[data + 0x0260..data + 0x0270].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        rom[data + 0x0270..data + 0x02c0].fill(0xcc);

        // Song 0 at data+0x0120: 4 channel streams
        let s0 = 0x0300u16;
        let s_empty = 0x0320u16;
        rom[data + 0x0120..data + 0x0122].copy_from_slice(&s0.to_le_bytes());
        rom[data + 0x0122..data + 0x0124].copy_from_slice(&s_empty.to_le_bytes());
        rom[data + 0x0124..data + 0x0126].copy_from_slice(&s_empty.to_le_bytes());
        rom[data + 0x0126..data + 0x0128].copy_from_slice(&s_empty.to_le_bytes());

        // Stream 0: inst 0, three notes, end
        let stream0 = [0x00, 0x70, 0x10, 0x74, 0x10, 0x77, 0x10, 0x00, 0x00];
        rom[data + 0x0300..data + 0x0300 + stream0.len()].copy_from_slice(&stream0);
        // Empty stream: inst 0, end
        rom[data + 0x0320..data + 0x0323].copy_from_slice(&[0x00, 0x00, 0x00]);
        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_pair_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_pair_psg(&rom).expect("should discover pair-psg");
        assert_eq!(disc.songs.len(), 1);

        let wav = render_pair_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
