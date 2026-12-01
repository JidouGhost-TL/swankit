//! `'MUSIC   '`-chunk 4-channel PSG sound driver discovery and bounded preview synthesis.
//!
//! Architecture:
//! - Pure 4-channel WonderSwan PSG (channels 1-3 wavetable, channel 4 wavetable
//!   or LFSR noise; no Sound DMA, no channel-2 PCM voice).
//! - Each song is a self-describing chunk beginning with the 8-byte ASCII magic
//!   `"MUSIC   "`, followed by a `u16` chunk size, channel count (`1..=4`), song
//!   ID, and self-relative `u16` channel stream pointers.
//! - Ticked once per WonderSwan VBlank (~75.47 Hz) using a fractional tempo
//!   accumulator (`mod 0x5E`), 60-step 4-bit nibble attack/sustain and release
//!   envelopes, 32-step stereo pan tables, portamento, vibrato, and tremolo.

use crate::hardware::{CPU_HZ, OUTPUT_HZ};
use crate::preview::{
    clamp_render_seconds, DiscoveredTrack, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS,
    PREVIEW_MAX_EVENTS,
};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// 8-byte chunk header magic.
const MUSIC_MAGIC: &[u8; 8] = b"MUSIC   ";

/// 11-bit period table prefix (first 8 semitones = 16 bytes).
const PITCH_TABLE_PREFIX: [u8; 16] = [
    0x3c, 0x02, 0x91, 0x02, 0xdd, 0x02, 0x22, 0x03, 0x6e, 0x03, 0xb1, 0x03, 0xed, 0x03, 0x23, 0x04,
];

/// Stereo pan-left table prefix (first 16 entries, immediately after the 96-word pitch table).
const PAN_LEFT_PREFIX: [u8; 16] = [
    32, 32, 31, 31, 30, 30, 29, 29, 28, 28, 27, 27, 26, 26, 25, 24,
];

/// Table offsets relative to the start of the 96-word pitch table.
const PAN_LEFT_REL: usize = 0x0c0;
const PAN_RIGHT_REL: usize = 0x0e0;
const WAVE_TABLE_REL: usize = 0x100;
const ENV_TABLE_REL: usize = 0x300;
const REL_TABLE_REL: usize = 0x700;
const MIN_TABLE_BLOCK_LEN: usize = 0x800;

/// Built-in note/tie/rest duration table (indices 0..11; index 11 reads u8).
const DURATIONS: [u8; 11] = [0xc0, 0x60, 0x30, 0x18, 0x0c, 0x06, 0x03, 0x20, 0x10, 0x08, 0x04];

const MAX_CHUNKS: usize = 256;
const MAX_COMMANDS_PER_TICK: usize = 256;
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered `'MUSIC   '` song chunk in a ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicChunkTrack {
    pub song_id: u8,
    pub chunk_offset: usize,
    pub chunk_size: usize,
    pub num_channels: u8,
    /// Per-channel stream offsets relative to `chunk_offset` (`None` = inactive).
    pub channel_offsets: [Option<usize>; 4],
}

/// Complete static discovery result for one `'MUSIC   '`-chunk PSG driver ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicChunkDiscovery {
    pub pitch_table_offset: usize,
    pub lfo_table_offset: Option<usize>,
    pub tracks: Vec<MusicChunkTrack>,
}

impl MusicChunkDiscovery {
    /// Convert discovered chunks into shared `preview::DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        for (idx, t) in self.tracks.iter().enumerate() {
            let channels: Vec<u8> = t
                .channel_offsets
                .iter()
                .enumerate()
                .filter_map(|(c, opt)| opt.map(|_| c as u8))
                .collect();
            let track_count = channels.len().max(1) as u16;
            out.push(DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: t.chunk_offset,
                first_track: u16::from(t.song_id),
                track_count,
                channels,
                estimated_seconds: 30.0,
                kind: "bgm".to_owned(),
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
    let bytes = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Auto-detect a `'MUSIC   '`-chunk PSG sound driver in `rom` and enumerate all
/// valid song chunks.
pub fn discover_music_chunk_psg(rom: &[u8]) -> Result<MusicChunkDiscovery> {
    if rom.len() < MIN_TABLE_BLOCK_LEN {
        return Err(Error::Unsupported(
            "ROM too small for music-chunk PSG driver".into(),
        ));
    }

    // Locate the pitch table and confirm the stereo pan table sits at +0x0C0.
    let mut search = 0usize;
    let mut pitch_table_offset = None;
    while search + MIN_TABLE_BLOCK_LEN <= rom.len() {
        let Some(rel) = find_subslice(&rom[search..], &PITCH_TABLE_PREFIX) else {
            break;
        };
        let cand = search + rel;
        if cand + MIN_TABLE_BLOCK_LEN <= rom.len()
            && rom[cand + PAN_LEFT_REL..cand + PAN_LEFT_REL + PAN_LEFT_PREFIX.len()]
                == PAN_LEFT_PREFIX
        {
            pitch_table_offset = Some(cand);
            break;
        }
        search = cand + 1;
    }

    let pitch_table_offset = pitch_table_offset
        .ok_or_else(|| Error::Unsupported("music-chunk PSG pitch/pan tables not found".into()))?;

    // Optionally locate the 128-byte-stride LFO table from opcode 0xB9 (`shl ax,7; add ax,<lfo>`).
    let lfo_table_offset = {
        let win_start = pitch_table_offset.saturating_sub(0x1000);
        let win = &rom[win_start..pitch_table_offset];
        let pt_sym = find_subslice(win, &[0x81, 0xc7]).and_then(|p| read_u16_le(win, p + 2));
        let lfo_sym = find_subslice(win, &[0xc1, 0xe0, 0x07, 0x05])
            .and_then(|p| read_u16_le(win, p + 4));
        match (pt_sym, lfo_sym) {
            (Some(pt), Some(lfo)) => pitch_table_offset
                .checked_sub(usize::from(pt))
                .and_then(|seg_base| seg_base.checked_add(usize::from(lfo)))
                .filter(|&off| off + 128 <= rom.len()),
            _ => None,
        }
    };

    // Scan ROM for all valid "MUSIC   " chunks.
    let mut tracks = Vec::new();
    let mut pos = 0usize;
    while pos + 0x18 <= rom.len() && tracks.len() < MAX_CHUNKS {
        let Some(rel) = find_subslice(&rom[pos..], MUSIC_MAGIC) else {
            break;
        };
        let chunk_off = pos + rel;
        if chunk_off + 0x18 > rom.len() {
            break;
        }
        let chunk_size = usize::from(read_u16_le(rom, chunk_off + 8).unwrap_or(0));
        let num_channels = rom[chunk_off + 10];
        let song_id = rom[chunk_off + 11];
        if chunk_size >= 0x18
            && chunk_off + chunk_size <= rom.len()
            && (1..=4).contains(&num_channels)
        {
            let mut ch_offs = [None; 4];
            let mut valid = true;
            for (ch, slot) in ch_offs.iter_mut().enumerate().take(usize::from(num_channels)) {
                let ptr_slot = 0x10 + ch * 2;
                let rel_off = usize::from(read_u16_le(rom, chunk_off + ptr_slot).unwrap_or(0));
                let target = ptr_slot.saturating_add(rel_off);
                if target < 0x10 + usize::from(num_channels) * 2 || target >= chunk_size {
                    valid = false;
                    break;
                }
                *slot = Some(target);
            }
            if valid {
                tracks.push(MusicChunkTrack {
                    song_id,
                    chunk_offset: chunk_off,
                    chunk_size,
                    num_channels,
                    channel_offsets: ch_offs,
                });
                pos = chunk_off + chunk_size;
                continue;
            }
        }
        pos = chunk_off + 8;
    }

    if tracks.is_empty() {
        return Err(Error::Unsupported(
            "no valid MUSIC chunks found in ROM".into(),
        ));
    }

    Ok(MusicChunkDiscovery {
        pitch_table_offset,
        lfo_table_offset,
        tracks,
    })
}

#[derive(Debug, Clone, Copy)]
struct MusicChannel {
    pc: Option<usize>,
    tick_rem: i16,
    gate_rem: i16,
    note_on: bool,
    in_release: bool,
    slur: bool,
    noise_en: bool,
    noise_tap: u8,
    wave_dirty: bool,
    wave_id: u8,
    env_id: u8,
    rel_id: u8,
    env_step: u8,
    octave_base: u8,
    note_num: u8,
    transpose: i8,
    detune: i8,
    pitch_fp: u32, // 16.16 fixed-point period (upper 16 bits = period)
    pitch_slide_rem: u16,
    pitch_slide_delta: i32,
    vol_fp: u16, // 8.8 fixed-point volume
    vol_slide_rem: u16,
    vol_slide_delta: i16,
    pan_fp: u16, // 8.8 fixed-point pan (0..31 in high byte)
    pan_slide_rem: u16,
    pan_slide_delta: i16,
    saved_vol_l: u8,
    saved_vol_r: u8,
    loop_sp: usize,
    loop_addr: [usize; 4],
    loop_cnt: [u16; 4],
}

impl MusicChannel {
    fn new(start_pc: Option<usize>) -> Self {
        Self {
            pc: start_pc,
            tick_rem: 1,
            gate_rem: 0,
            note_on: false,
            in_release: false,
            slur: false,
            noise_en: false,
            noise_tap: 0,
            wave_dirty: true,
            wave_id: 0,
            env_id: 0,
            rel_id: 0,
            env_step: 0,
            octave_base: 0x18,
            note_num: 0,
            transpose: 0,
            detune: 0,
            pitch_fp: 0,
            pitch_slide_rem: 0,
            pitch_slide_delta: 0,
            vol_fp: 0x0f00,
            vol_slide_rem: 0,
            vol_slide_delta: 0,
            pan_fp: 0x1000,
            pan_slide_rem: 0,
            pan_slide_delta: 0,
            saved_vol_l: 0,
            saved_vol_r: 0,
            loop_sp: 0,
            loop_addr: [0; 4],
            loop_cnt: [0; 4],
        }
    }

    fn key_off(&mut self) {
        if self.note_on && !self.in_release {
            self.in_release = true;
            self.env_step = 0;
        }
    }
}

fn compute_slide_delta(cur_hi: u8, target: u8, steps: u16) -> i16 {
    if steps == 0 || cur_hi == target {
        return 0;
    }
    let diff = (i32::from(target) - i32::from(cur_hi)) << 8;
    (diff / i32::from(steps)) as i16
}

fn pitch_at(rom: &[u8], pitch_base: usize, note_idx: u8) -> u16 {
    let idx = usize::from(note_idx.min(95));
    read_u16_le(rom, pitch_base + idx * 2).unwrap_or(0x0400)
}

/// Synthesize one discovered `'MUSIC   '` chunk into a bounded 16-bit stereo
/// 24 kHz PCM WAV buffer.
pub fn render_music_chunk_track_wav(
    rom: &[u8],
    disc: &MusicChunkDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let chunk = rom
        .get(track.chunk_offset..track.chunk_offset + track.chunk_size)
        .ok_or_else(|| Error::Malformed("music chunk slice out of bounds".into()))?;
    let pt_base = disc.pitch_table_offset;
    if pt_base + MIN_TABLE_BLOCK_LEN > rom.len() {
        return Err(Error::Malformed(
            "music-chunk PSG table block out of bounds".into(),
        ));
    }

    let seconds = clamp_render_seconds(max_seconds);
    let max_ticks = (((f64::from(seconds) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64)
        .round() as u32)
        .clamp(1, 20_000);

    let mut channels = [
        MusicChannel::new(track.channel_offsets[0]),
        MusicChannel::new(track.channel_offsets[1]),
        MusicChannel::new(track.channel_offsets[2]),
        MusicChannel::new(track.channel_offsets[3]),
    ];

    let mut tempo_fp: u16 = 0x0100;
    let mut tempo_slide_rem: u16 = 0;
    let mut tempo_slide_delta: i16 = 0;
    let mut tempo_acc: i16 = 1;

    let mut wave_ram = [0u8; 64];
    let w0 = &rom[pt_base + WAVE_TABLE_REL..pt_base + WAVE_TABLE_REL + 16];
    for c in 0..4 {
        wave_ram[c * 16..(c + 1) * 16].copy_from_slice(w0);
    }

    let mut events = Vec::with_capacity(8192);
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Write {
            port: 0x8f,
            value: 0x08,
        },
    });
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Write {
            port: 0x91,
            value: 0x0f,
        },
    });
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Write {
            port: 0x90,
            value: 0x00,
        },
    });
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Waves(WaveBank::decode(&wave_ram)?),
    });

    let mut last_noise_reg = 0xffu8;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0u32;

    for tick in 0..max_ticks {
        if events.len() >= PREVIEW_MAX_EVENTS {
            break;
        }
        let cycle = u64::from(tick).saturating_mul(DEFAULT_CYCLES_PER_TICK);

        let tempo_step = ((tempo_fp >> 8) as u8).max(1);
        tempo_acc -= i16::from(tempo_step);
        let mut sub_steps = 0usize;
        while tempo_acc <= 0 && sub_steps < 8 {
            sub_steps += 1;
            tempo_acc += 0x5e;

            if tempo_slide_rem > 0 {
                tempo_slide_rem -= 1;
                tempo_fp = tempo_fp.wrapping_add(tempo_slide_delta as u16);
            }

            for ch in &mut channels {
                if ch.pc.is_none() {
                    continue;
                }
                ch.tick_rem -= 1;
                if ch.tick_rem <= 0 {
                    let mut cmds = 0usize;
                    while ch.tick_rem <= 0 && cmds < MAX_COMMANDS_PER_TICK {
                        cmds += 1;
                        let Some(pc) = ch.pc else { break };
                        let Some(&op) = chunk.get(pc) else {
                            ch.pc = None;
                            ch.key_off();
                            break;
                        };
                        ch.pc = Some(pc + 1);

                        if op < 0xa8 {
                            let d_idx = usize::from(op % 12);
                            let dur = if d_idx < 11 {
                                u16::from(DURATIONS[d_idx])
                            } else {
                                let p = ch.pc.unwrap();
                                let d = chunk.get(p).copied().unwrap_or(1);
                                ch.pc = Some(p + 1);
                                u16::from(d)
                            };
                            let dur_i16 = (dur as i16).max(1);
                            if op < 0x90 {
                                // Note on
                                let semitone = op / 12;
                                ch.note_num = ch.octave_base.wrapping_add(semitone);
                                let eff_note = ch.note_num.wrapping_add(ch.transpose as u8);
                                let period = pitch_at(rom, pt_base, eff_note);
                                ch.pitch_fp = u32::from(period) << 16;
                                ch.pitch_slide_rem = 0;
                                ch.tick_rem += dur_i16;
                                if ch.slur {
                                    ch.slur = false;
                                    ch.gate_rem = dur_i16;
                                } else {
                                    ch.gate_rem = (dur_i16 - 1).max(1);
                                }
                                ch.note_on = true;
                                ch.in_release = false;
                                ch.env_step = 0;
                            } else if op < 0x9c {
                                // Tie / hold
                                ch.tick_rem += dur_i16;
                                ch.gate_rem += dur_i16;
                            } else {
                                // Rest / key-off
                                ch.tick_rem += dur_i16;
                                ch.gate_rem = dur_i16;
                                ch.pitch_slide_rem = 0;
                                ch.key_off();
                            }
                            continue;
                        }

                        let read_arg = |ch: &mut MusicChannel| -> u8 {
                            let p = ch.pc.unwrap_or(chunk.len());
                            let v = chunk.get(p).copied().unwrap_or(0);
                            ch.pc = Some(p + 1);
                            v
                        };

                        match op {
                            0xa8 => {
                                ch.pc = None;
                                ch.key_off();
                                break;
                            }
                            0xa9 => {
                                ch.wave_id = read_arg(ch);
                                ch.wave_dirty = true;
                            }
                            0xaa => {
                                ch.detune = read_arg(ch) as i8;
                            }
                            0xab => {
                                ch.detune = ch.detune.wrapping_add(read_arg(ch) as i8);
                            }
                            0xac => {
                                let len = read_arg(ch);
                                let semi = read_arg(ch) as i8;
                                let steps = if len == 0 { 256u16 } else { u16::from(len) };
                                ch.note_num = ch.note_num.wrapping_add(semi as u8);
                                let target_note = ch.note_num.wrapping_add(ch.transpose as u8);
                                let target_period = pitch_at(rom, pt_base, target_note);
                                let cur_period = (ch.pitch_fp >> 16) as u16;
                                let diff = (i32::from(target_period) - i32::from(cur_period)) << 16;
                                ch.pitch_slide_delta = diff / i32::from(steps);
                                ch.pitch_slide_rem = steps;
                            }
                            0xad => {
                                let oct = read_arg(ch);
                                ch.octave_base = oct.wrapping_mul(12);
                            }
                            0xae => {
                                let next = ch.octave_base.wrapping_add(12);
                                ch.octave_base = if next >= 96 { next - 96 } else { next };
                            }
                            0xaf => {
                                ch.octave_base = if ch.octave_base >= 12 {
                                    ch.octave_base - 12
                                } else {
                                    ch.octave_base + 84
                                };
                            }
                            0xb0 => {
                                let v = read_arg(ch);
                                ch.vol_fp = u16::from(v) << 8;
                                ch.vol_slide_rem = 0;
                            }
                            0xb1 => {
                                let len = read_arg(ch);
                                let target = read_arg(ch);
                                let steps = if len == 0 { 256u16 } else { u16::from(len) };
                                ch.vol_fp &= 0xff00;
                                ch.vol_slide_delta =
                                    compute_slide_delta((ch.vol_fp >> 8) as u8, target, steps);
                                ch.vol_slide_rem = if ch.vol_slide_delta == 0 { 0 } else { steps };
                            }
                            0xb2 => {
                                let p = read_arg(ch) & 0x1f;
                                ch.pan_fp = u16::from(p) << 8;
                                ch.pan_slide_rem = 0;
                            }
                            0xb3 => {
                                let len = read_arg(ch);
                                let target = read_arg(ch) & 0x1f;
                                let steps = if len == 0 { 256u16 } else { u16::from(len) };
                                ch.pan_fp &= 0xff00;
                                ch.pan_slide_delta =
                                    compute_slide_delta((ch.pan_fp >> 8) as u8, target, steps);
                                ch.pan_slide_rem = if ch.pan_slide_delta == 0 { 0 } else { steps };
                            }
                            0xb4 => {
                                ch.noise_tap = read_arg(ch) & 7;
                                ch.noise_en = true;
                            }
                            0xb5 => {
                                ch.noise_en = false;
                            }
                            0xb6 => {
                                ch.transpose = read_arg(ch) as i8;
                            }
                            0xb7 => {
                                ch.transpose = ch.transpose.wrapping_add(read_arg(ch) as i8);
                            }
                            0xb8 => {
                                ch.env_id = read_arg(ch);
                            }
                            0xb9 => {
                                let _lfo_id = read_arg(ch);
                                let _depth = read_arg(ch);
                            }
                            0xba | 0xbe | 0xdb | 0xd9 | 0xda => {
                                let _ = read_arg(ch);
                            }
                            0xbb | 0xbf | 0xd7 | 0xdc => {}
                            0xbc => {
                                ch.rel_id = read_arg(ch);
                            }
                            0xbd => {
                                let _lfo_id = read_arg(ch);
                                let _depth = read_arg(ch);
                            }
                            0xc0 => {
                                ch.loop_sp = (ch.loop_sp + 1) & 3;
                                ch.loop_addr[ch.loop_sp] = ch.pc.unwrap_or(0);
                                ch.loop_cnt[ch.loop_sp] = 0;
                            }
                            0xc1 => {
                                let p = ch.pc.unwrap_or(chunk.len());
                                let target_cnt = chunk.get(p).copied().unwrap_or(1);
                                ch.loop_cnt[ch.loop_sp] = ch.loop_cnt[ch.loop_sp].wrapping_add(1);
                                if ch.loop_cnt[ch.loop_sp] == u16::from(target_cnt) {
                                    ch.pc = Some(p + 1);
                                    ch.loop_sp = ch.loop_sp.wrapping_sub(1) & 3;
                                } else {
                                    ch.pc = Some(ch.loop_addr[ch.loop_sp]);
                                }
                            }
                            0xc2 => {
                                ch.pc = Some(ch.loop_addr[ch.loop_sp]);
                            }
                            0xc3 => {
                                ch.slur = true;
                            }
                            0xd0 => {
                                let t = read_arg(ch);
                                tempo_fp = u16::from(t) << 8;
                                tempo_slide_rem = 0;
                            }
                            0xd1 => {
                                let len = read_arg(ch);
                                let target = read_arg(ch);
                                let steps = if len == 0 { 256u16 } else { u16::from(len) };
                                tempo_fp &= 0xff00;
                                tempo_slide_delta =
                                    compute_slide_delta((tempo_fp >> 8) as u8, target, steps);
                                tempo_slide_rem = if tempo_slide_delta == 0 { 0 } else { steps };
                            }
                            0xd2 => {
                                let p = ch.pc.unwrap_or(chunk.len());
                                let rel = read_u16_le(chunk, p).unwrap_or(2) as i16;
                                let next = (p as isize).wrapping_add(isize::from(rel));
                                if next >= 0 && (next as usize) < chunk.len() {
                                    ch.pc = Some(next as usize);
                                } else {
                                    ch.pc = None;
                                    break;
                                }
                            }
                            0xd3 => {
                                let p = ch.pc.unwrap_or(chunk.len());
                                let cond = chunk.get(p).copied().unwrap_or(1) as i8;
                                if cond <= 0 {
                                    let rel = read_u16_le(chunk, p + 1).unwrap_or(2) as i16;
                                    let next = ((p + 1) as isize).wrapping_add(isize::from(rel));
                                    if next >= 0 && (next as usize) < chunk.len() {
                                        ch.pc = Some(next as usize);
                                    } else {
                                        ch.pc = None;
                                        break;
                                    }
                                } else {
                                    ch.pc = Some(p + 3);
                                }
                            }
                            0xd4 | 0xd5 => {
                                ch.pc = Some(ch.pc.unwrap_or(chunk.len()) + 3);
                            }
                            0xd6 | 0xd8 => {
                                ch.pc = Some(ch.pc.unwrap_or(chunk.len()) + 2);
                            }
                            _ => {
                                ch.pc = None;
                                ch.key_off();
                                break;
                            }
                        }
                    }
                } else {
                    ch.gate_rem -= 1;
                    if ch.gate_rem == 0 {
                        ch.key_off();
                    }
                }

                // Per-sequencer-tick slides.
                if ch.vol_slide_rem > 0 {
                    ch.vol_slide_rem -= 1;
                    ch.vol_fp = ch.vol_fp.wrapping_add(ch.vol_slide_delta as u16);
                }
                if ch.pan_slide_rem > 0 {
                    ch.pan_slide_rem -= 1;
                    ch.pan_fp = ch.pan_fp.wrapping_add(ch.pan_slide_delta as u16);
                }
                if ch.pitch_slide_rem > 0 {
                    ch.pitch_slide_rem -= 1;
                    ch.pitch_fp = ch.pitch_fp.wrapping_add(ch.pitch_slide_delta as u32);
                }
            }
        }

        // Hardware write pass (every VBlank).
        let mut ctrl_mask = 0u8;
        let mut noise_cmd = 0u8;

        for (ch_idx, ch) in channels.iter_mut().enumerate() {
            if !ch.note_on {
                continue;
            }
            let step = ch.env_step;
            if ch.env_step < 0x3b {
                ch.env_step += 1;
            }
            let table_base = if ch.in_release {
                pt_base + REL_TABLE_REL + usize::from(ch.rel_id & 0x07) * 32
            } else {
                pt_base + ENV_TABLE_REL + usize::from(ch.env_id & 0x1f) * 32
            };
            let env_byte = rom
                .get(table_base + usize::from(step >> 1))
                .copied()
                .unwrap_or(0);
            let nibble = if step & 1 != 0 {
                env_byte >> 4
            } else {
                env_byte & 0x0f
            };
            if nibble == 0 {
                ch.note_on = false;
                ch.in_release = false;
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x88 + ch_idx as u8,
                        value: 0,
                    },
                });
                continue;
            }

            ctrl_mask |= 1 << ch_idx;
            if ch_idx == 3 && ch.noise_en {
                noise_cmd = ch.noise_tap | 0x80;
            }

            let env_scale = u16::from(nibble) + 1;
            let vol_byte = if ch.in_release {
                let vl = ((u16::from(ch.saved_vol_l) * env_scale) >> 4).min(15) as u8;
                let vr = ((u16::from(ch.saved_vol_r) * env_scale) >> 4).min(15) as u8;
                (vl << 4) | vr
            } else {
                let ch_vol = u16::from((ch.vol_fp >> 8) as u8);
                let v = (env_scale * ch_vol) >> 4;
                let pan_idx = ((ch.pan_fp >> 8) as usize) & 0x1f;
                let pl = u16::from(rom[pt_base + PAN_LEFT_REL + pan_idx]);
                let pr = u16::from(rom[pt_base + PAN_RIGHT_REL + pan_idx]);
                let vl = ((pl * v) >> 5).min(15) as u8;
                let vr = ((pr * v) >> 5).min(15) as u8;
                ch.saved_vol_l = vl;
                ch.saved_vol_r = vr;
                (vl << 4) | vr
            };
            events.push(CycleEvent {
                cycle,
                action: Action::Write {
                    port: 0x88 + ch_idx as u8,
                    value: vol_byte,
                },
            });

            let period = ((ch.pitch_fp >> 16) as u16)
                .wrapping_add(i16::from(ch.detune) as u16)
                & 0x07ff;
            let freq_port = 0x80 + (ch_idx as u8) * 2;
            events.push(CycleEvent {
                cycle,
                action: Action::Write {
                    port: freq_port,
                    value: (period & 0xff) as u8,
                },
            });
            events.push(CycleEvent {
                cycle,
                action: Action::Write {
                    port: freq_port + 1,
                    value: (period >> 8) as u8,
                },
            });

            if ch.wave_dirty {
                ch.wave_dirty = false;
                let w_off = pt_base + WAVE_TABLE_REL + usize::from(ch.wave_id & 0x1f) * 16;
                if let Some(w_bytes) = rom.get(w_off..w_off + 16) {
                    wave_ram[ch_idx * 16..(ch_idx + 1) * 16].copy_from_slice(w_bytes);
                    if let Ok(bank) = WaveBank::decode(&wave_ram) {
                        events.push(CycleEvent {
                            cycle,
                            action: Action::Waves(bank),
                        });
                    }
                }
            }
        }

        let noise_reg = if noise_cmd & 0x80 != 0 {
            ctrl_mask |= 0x80;
            (noise_cmd & 7) | 0x18
        } else {
            0x00
        };
        if noise_reg != last_noise_reg {
            last_noise_reg = noise_reg;
            events.push(CycleEvent {
                cycle,
                action: Action::Write {
                    port: 0x8e,
                    value: noise_reg,
                },
            });
        }
        events.push(CycleEvent {
            cycle,
            action: Action::Write {
                port: 0x90,
                value: ctrl_mask,
            },
        });

        simulated_ticks = tick + 1;
        if channels.iter().all(|c| c.pc.is_none() && !c.note_on) {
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
        .ok_or_else(|| Error::Malformed("music-chunk PSG render cycle count overflow".into()))?;
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let frames = usize::try_from(total_cycles / 128)
        .map_err(|_| Error::Malformed("WAV frame count overflow".into()))?
        .clamp(1, max_allowed_frames);

    let pcm = render_cycles(&events, frames, CounterReload::NextPeriod)?;
    pcm.to_wav_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_music_chunk_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x4000];
        let pt = 0x1000usize;

        // Pitch table: 96 entries (first 8 match PITCH_TABLE_PREFIX)
        rom[pt..pt + 16].copy_from_slice(&PITCH_TABLE_PREFIX);
        for i in 8..96usize {
            let period = (0x0440 + i * 4).min(0x07f0) as u16;
            rom[pt + i * 2..pt + i * 2 + 2].copy_from_slice(&period.to_le_bytes());
        }
        // Pan L & R
        rom[pt + PAN_LEFT_REL..pt + PAN_LEFT_REL + 16].copy_from_slice(&PAN_LEFT_PREFIX);
        rom[pt + PAN_LEFT_REL + 16..pt + PAN_LEFT_REL + 32].fill(24);
        rom[pt + PAN_RIGHT_REL..pt + PAN_RIGHT_REL + 32].fill(24);
        // Wave 0: 50% square
        rom[pt + WAVE_TABLE_REL..pt + WAVE_TABLE_REL + 8].fill(0x00);
        rom[pt + WAVE_TABLE_REL + 8..pt + WAVE_TABLE_REL + 16].fill(0xff);
        // Env 0: full sustain (0xFF)
        rom[pt + ENV_TABLE_REL..pt + ENV_TABLE_REL + 30].fill(0xff);
        // Rel 0: immediate silence (0x00)
        rom[pt + REL_TABLE_REL..pt + REL_TABLE_REL + 30].fill(0x00);

        // One MUSIC chunk at 0x2000 (4 channels; ch0 plays notes, ch1..3 end immediately)
        let c = 0x2000usize;
        rom[c..c + 8].copy_from_slice(MUSIC_MAGIC);
        // Stream layout starting at +0x18:
        // ch0: tempo 0x5E (D0 5E), oct 2 (AD 02), vol 15 (B0 0F), pan 16 (B2 10),
        //      note C quarter (0x02), E quarter (0x32), G quarter (0x56), end (A8)
        let ch0 = [0xd0u8, 0x5e, 0xad, 0x02, 0xb0, 0x0f, 0xb2, 0x10, 0x02, 0x32, 0x56, 0xa8];
        let ch_end = [0xa8u8];
        let ch0_off = 0x18usize;
        let ch1_off = ch0_off + ch0.len();
        let ch2_off = ch1_off + 1;
        let ch3_off = ch2_off + 1;
        let chunk_size = ch3_off + 1;

        rom[c + 8..c + 10].copy_from_slice(&(chunk_size as u16).to_le_bytes());
        rom[c + 10] = 4;
        rom[c + 11] = 1;
        rom[c + 12] = 0x7f;
        // Self-relative channel pointers at +0x10, +0x12, +0x14, +0x16
        rom[c + 0x10..c + 0x12].copy_from_slice(&((ch0_off - 0x10) as u16).to_le_bytes());
        rom[c + 0x12..c + 0x14].copy_from_slice(&((ch1_off - 0x12) as u16).to_le_bytes());
        rom[c + 0x14..c + 0x16].copy_from_slice(&((ch2_off - 0x14) as u16).to_le_bytes());
        rom[c + 0x16..c + 0x18].copy_from_slice(&((ch3_off - 0x16) as u16).to_le_bytes());

        rom[c + ch0_off..c + ch0_off + ch0.len()].copy_from_slice(&ch0);
        rom[c + ch1_off..c + ch1_off + 1].copy_from_slice(&ch_end);
        rom[c + ch2_off..c + ch2_off + 1].copy_from_slice(&ch_end);
        rom[c + ch3_off..c + ch3_off + 1].copy_from_slice(&ch_end);

        rom
    }

    #[test]
    fn rejects_empty_and_zeroed_roms() {
        assert!(discover_music_chunk_psg(&[]).is_err());
        assert!(discover_music_chunk_psg(&vec![0u8; 0x2000]).is_err());
    }

    #[test]
    fn discovers_and_renders_synthetic_music_chunk_track() {
        let rom = build_synthetic_music_chunk_rom();
        let disc = discover_music_chunk_psg(&rom).expect("discover music-chunk psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_music_chunk_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let pcm = &wav[44..];
        let peak = pcm
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible synthesis, got peak={peak}");
    }
}
