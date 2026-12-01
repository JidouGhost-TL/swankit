//! Variable-length-duration 4-channel PSG + Channel-2 Sound DMA PCM driver.
//!
//! Architecture:
//! - 8 virtual sequence slots (4 BGM slots `4..7`, 4 SFX slots `0..3`) mapped
//!   onto the 4 WonderSwan PSG channels, ticked at VBlank (75 Hz, 40,704 cycles).
//! - Each song header begins with `(ch_mask: u8, priority: u8, seq_seg: u16)`
//!   followed by one `u16` stream offset per set bit in `ch_mask`.
//! - Notes `< 0x80` carry two 7-bit big-endian VLQ durations (`gate`, `off`),
//!   scaled by per-channel timebase (`0x87`); `gate == 0` encodes a rest.
//! - Supports far-pointer 16-byte 4-bit wavetables (`0x82`), multi-stage ADSR
//!   volume envelopes (`0x8E`), vibrato tables (`0x8C`), Ch3 hardware sweep
//!   (`0x88`), Ch4 LFSR noise (`0x85`), subroutines (`0x92`/`0x93`), loops
//!   (`0x95`/`0x96`), and Ch2 Sound DMA PCM playback (`0x8F`).

use crate::hardware::{CPU_HZ, DMA_RATES, OUTPUT_HZ};
use crate::preview::{
    clamp_render_seconds, DiscoveredTrack, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS,
    PREVIEW_MAX_EVENTS,
};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// Distinctive 14-byte prefix of the driver's 11-bit period table (`0x0244..0x03F2`).
const PITCH_TABLE_PREFIX: [u8; 14] = [
    0x44, 0x02, 0x97, 0x02, 0xe5, 0x02, 0x2e, 0x03, 0x73, 0x03, 0xb5, 0x03, 0xf2, 0x03,
];

/// Song-table launcher tail: `mov dl, dh; xor dh, dh; add dx, dx; add bx, dx; mov bp, [bx]`.
const LAUNCHER_TAIL: [u8; 10] = [0x8a, 0xd6, 0x32, 0xf6, 0x03, 0xd2, 0x03, 0xda, 0x8b, 0x2f];

/// Total 16-bit entries stored in the period table starting at `PITCH_TABLE_PREFIX`.
const PITCH_TABLE_LEN: usize = 108;
/// Index of note `0` within `pitch_table` (offset `+0x18` bytes = 12 words).
const PITCH_BASE_INDEX: usize = 12;
/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum subroutine call nesting depth.
const MAX_CALL_STACK: usize = 4;
/// Silence tail in VBlank ticks appended after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 15;

/// Default 50% square waveform used if a channel plays before `0x82`.
const DEFAULT_SQUARE_WAVE: [u8; 16] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// One discovered song or sound-effect entry in a VLQ PSG+DMA table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaPsgTrack {
    pub index: usize,
    pub is_bgm: bool,
    pub ch_mask: u8,
    pub header_offset: usize,
    pub seq_seg: u16,
    /// Active hardware channels `(hw_ch 0..3, stream_offset)`.
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for a VLQ PSG+DMA ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaPsgDiscovery {
    pub data_segment: u16,
    pub table_offset: u16,
    pub segment_file_offset: usize,
    pub pitch_table: [u16; PITCH_TABLE_LEN],
    pub tracks: Vec<DmaPsgTrack>,
}

impl DmaPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata (BGM first, then SFX).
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

/// Map a WonderSwan linear `seg:off` (in `0x40000..=0xFFFFF`) into the ROM image.
fn seg_off_to_rom(rom_len: usize, seg: u16, off: u16) -> Option<usize> {
    let lin = ((u32::from(seg) << 4).wrapping_add(u32::from(off))) & 0x000f_ffff;
    if lin < 0x40000 {
        return None;
    }
    let from_end = 0x100000usize.checked_sub(lin as usize)?;
    rom_len.checked_sub(from_end).filter(|&pos| pos < rom_len)
}

fn read_u8_far(rom: &[u8], seg: u16, off: u16) -> Option<u8> {
    let pos = seg_off_to_rom(rom.len(), seg, off)?;
    rom.get(pos).copied()
}

fn read_u16_far(rom: &[u8], seg: u16, off: u16) -> Option<u16> {
    let lo = read_u8_far(rom, seg, off)?;
    let hi = read_u8_far(rom, seg, off.wrapping_add(1))?;
    Some(u16::from_le_bytes([lo, hi]))
}

/// Decode a 1- or 2-byte big-endian 7-bit VLQ at `seg:off`, returning `(value, bytes_read)`.
fn read_vlq(rom: &[u8], seg: u16, off: u16) -> Option<(u16, u16)> {
    let b0 = read_u8_far(rom, seg, off)?;
    if b0 & 0x80 == 0 {
        Some((u16::from(b0), 1))
    } else {
        let b1 = read_u8_far(rom, seg, off.wrapping_add(1))?;
        let val = (u16::from(b0 & 0x7f) << 7) | u16::from(b1);
        Some((val, 2))
    }
}

/// Auto-detect a VLQ PSG+DMA sound driver and enumerate its BGM and SFX tracks.
pub fn discover_dma_psg(rom: &[u8]) -> Result<DmaPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for VLQ PSG+DMA driver".into()));
    }

    // 1. Locate the 108-word pitch table.
    let pitch_off = rom
        .windows(PITCH_TABLE_PREFIX.len())
        .position(|w| w == PITCH_TABLE_PREFIX)
        .ok_or_else(|| Error::Malformed("VLQ PSG+DMA pitch table not found".into()))?;
    if pitch_off + PITCH_TABLE_LEN * 2 > rom.len() {
        return Err(Error::Malformed("VLQ PSG+DMA pitch table truncated".into()));
    }
    let mut pitch_table = [0u16; PITCH_TABLE_LEN];
    for (i, slot) in pitch_table.iter_mut().enumerate() {
        let p = pitch_off + i * 2;
        *slot = u16::from_le_bytes([rom[p], rom[p + 1]]);
    }

    // 2. Locate the song-table launcher (`cmp dh, cnt; jae rel; mov ax, seg; mov ds, ax; mov ch, dh; mov bx, off; ...`).
    let mut launcher: Option<(usize, u16, u16)> = None;
    let mut scan = 15usize;
    while scan + LAUNCHER_TAIL.len() <= rom.len() {
        if let Some(rel) = rom[scan..]
            .windows(LAUNCHER_TAIL.len())
            .position(|w| w == LAUNCHER_TAIL)
        {
            let h = scan + rel;
            let pre = &rom[h - 15..h];
            if pre[0] == 0x80
                && pre[1] == 0xfe
                && pre[3] == 0x73
                && pre[5] == 0xb8
                && pre[8..12] == [0x8e, 0xd8, 0x8a, 0xee]
                && pre[12] == 0xbb
            {
                let count = usize::from(pre[2]);
                let seg = u16::from_le_bytes([pre[6], pre[7]]);
                let off = u16::from_le_bytes([pre[13], pre[14]]);
                if count > 0 && seg >= 0x4000 {
                    launcher = Some((count, seg, off));
                    break;
                }
            }
            scan = h + 1;
        } else {
            break;
        }
    }

    let (count, data_segment, table_offset) =
        launcher.ok_or_else(|| Error::Malformed("VLQ PSG+DMA song launcher not found".into()))?;

    let segment_file_offset = seg_off_to_rom(rom.len(), data_segment, 0)
        .ok_or_else(|| Error::Malformed("VLQ PSG+DMA data segment unmapped".into()))?;

    // 3. Parse and validate all song/SFX headers.
    let mut bgm_tracks = Vec::new();
    let mut sfx_tracks = Vec::new();
    for idx in 0..count {
        let Some(hdr_off) = read_u16_far(rom, data_segment, table_offset.wrapping_add((idx * 2) as u16)) else {
            continue;
        };
        let Some(header_rom) = seg_off_to_rom(rom.len(), data_segment, hdr_off) else {
            continue;
        };
        let Some(ch_mask) = read_u8_far(rom, data_segment, hdr_off) else {
            continue;
        };
        let Some(seq_seg) = read_u16_far(rom, data_segment, hdr_off.wrapping_add(2)) else {
            continue;
        };
        if ch_mask == 0 || seq_seg < 0x4000 {
            continue;
        }
        let mut channels = Vec::new();
        let mut cursor = hdr_off.wrapping_add(4);
        let mut valid = true;
        for bit in 0..8u8 {
            if ch_mask & (1u8 << bit) != 0 {
                let Some(stream_off) = read_u16_far(rom, data_segment, cursor) else {
                    valid = false;
                    break;
                };
                if seg_off_to_rom(rom.len(), seq_seg, stream_off).is_none() {
                    valid = false;
                    break;
                }
                channels.push((bit & 3, stream_off));
                cursor = cursor.wrapping_add(2);
            }
        }
        if !valid || channels.is_empty() {
            continue;
        }
        let is_bgm = ch_mask & 0xf0 != 0;
        let track = DmaPsgTrack {
            index: idx,
            is_bgm,
            ch_mask,
            header_offset: header_rom,
            seq_seg,
            channels,
        };
        if is_bgm {
            bgm_tracks.push(track);
        } else {
            sfx_tracks.push(track);
        }
    }

    bgm_tracks.extend(sfx_tracks);
    if bgm_tracks.is_empty() {
        return Err(Error::Malformed("no valid VLQ PSG+DMA tracks found".into()));
    }

    Ok(DmaPsgDiscovery {
        data_segment,
        table_offset,
        segment_file_offset,
        pitch_table,
        tracks: bgm_tracks,
    })
}

#[derive(Clone)]
struct ChannelState {
    active: bool,
    hw_ch: u8,
    seg: u16,
    pc: u16,
    loop_seg: u16,
    loop_pc: u16,
    loop_count: u8,
    call_stack: [(u16, u16); MAX_CALL_STACK],
    call_depth: usize,
    timer: u16,
    off_time: u16,
    pitch: u16,
    /// Flags matching `[di+0x1e]`:
    /// bits 0..4 (`0x1f`): volume envelope state
    /// bit 5 (`0x20`): muted
    /// bit 6 (`0x40`): channel special mode (noise/sweep/voice)
    /// bit 9 (`0x200`): in rest / off-time phase
    /// bit 10 (`0x400`): Sound DMA active
    /// bit 11 (`0x800`): Ch4 noise mode
    /// bit 12 (`0x1000`): Ch3 sweep mode
    /// bit 13 (`0x2000`): note just triggered
    /// bit 14 (`0x4000`): skip-note mode (`0x97`/`0x98`)
    flags: u16,
    wave_seg: u16,
    wave_off: u16,
    wave_loaded: (u16, u16),
    volume: u8,
    transpose: i8,
    pan: u8,
    detune: i8,
    timebase: u8,
    vib_seg: u16,
    vib_off: u16,
    vib_delay: u16,
    vib_timer: u16,
    vib_idx: u8,
    env_seg: u16,
    env_off: u16,
    env_idx: u8,
    env_vol: u8,
    env_timer: i16,
    dma_end_cycle: u64,
}

impl ChannelState {
    fn new(hw_ch: u8, seg: u16, pc: u16) -> Self {
        Self {
            active: true,
            hw_ch,
            seg,
            pc,
            loop_seg: seg,
            loop_pc: pc,
            loop_count: 0,
            call_stack: [(0, 0); MAX_CALL_STACK],
            call_depth: 0,
            timer: 1,
            off_time: 0,
            pitch: 0,
            flags: 0,
            wave_seg: 0,
            wave_off: 0,
            wave_loaded: (0, 0),
            volume: 0xf0,
            transpose: 0,
            pan: 0xff,
            detune: 0,
            timebase: 1,
            vib_seg: 0,
            vib_off: 0,
            vib_delay: 0,
            vib_timer: 0,
            vib_idx: 0,
            env_seg: 0,
            env_off: 0,
            env_idx: 0,
            env_vol: 0,
            env_timer: 0,
            dma_end_cycle: 0,
        }
    }
}

struct SynthState {
    wave_ram: [u8; 64],
    snd_ctrl: u8,
    events: Vec<CycleEvent>,
}

impl SynthState {
    fn new() -> Result<Self> {
        let mut wave_ram = [0u8; 64];
        for ch in 0..4 {
            wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
        let mut events = Vec::with_capacity(4096);
        events.push(CycleEvent {
            cycle: 0,
            action: Action::Waves(WaveBank::decode(&wave_ram)?),
        });
        for &(port, value) in &[
            (0x90, 0x00),
            (0x88, 0x00),
            (0x89, 0x00),
            (0x8a, 0x00),
            (0x8b, 0x00),
            (0x8c, 0x00),
            (0x8d, 0x00),
            (0x8e, 0x00),
            (0x91, 0x0f),
            (0x94, 0x00),
        ] {
            events.push(CycleEvent {
                cycle: 0,
                action: Action::Write { port, value },
            });
        }
        Ok(Self {
            wave_ram,
            snd_ctrl: 0,
            events,
        })
    }

    fn write_port(&mut self, cycle: u64, port: u8, value: u8) {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Write { port, value },
            });
        }
    }

    fn write_pitch(&mut self, cycle: u64, hw_ch: u8, pitch: u16) {
        let p = pitch.min(0x07ff);
        let base = 0x80 + hw_ch * 2;
        self.write_port(cycle, base, p as u8);
        self.write_port(cycle, base + 1, (p >> 8) as u8);
    }

    fn write_ctrl(&mut self, cycle: u64, value: u8) {
        if value != self.snd_ctrl {
            self.snd_ctrl = value;
            self.write_port(cycle, 0x90, value);
        }
    }

    fn load_wave(&mut self, cycle: u64, hw_ch: u8, rom: &[u8], seg: u16, off: u16) {
        if seg < 0x4000 || self.events.len() >= PREVIEW_MAX_EVENTS {
            return;
        }
        let Some(pos) = seg_off_to_rom(rom.len(), seg, off) else {
            return;
        };
        let Some(slice) = rom.get(pos..pos + 16) else {
            return;
        };
        let base = usize::from(hw_ch) * 16;
        if self.wave_ram[base..base + 16] != *slice {
            self.wave_ram[base..base + 16].copy_from_slice(slice);
            if let Ok(wb) = WaveBank::decode(&self.wave_ram) {
                self.events.push(CycleEvent {
                    cycle,
                    action: Action::Waves(wb),
                });
            }
        }
    }
}

/// Synthesize one discovered VLQ PSG+DMA track into a 16-bit stereo 24 kHz PCM WAV buffer.
pub fn render_dma_psg_track_wav(
    rom: &[u8],
    disc: &DmaPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "dma-psg track index",
        value: track_index as u64,
    })?;

    let seconds = clamp_render_seconds(max_seconds);
    let max_ticks = (((f64::from(seconds) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64)
        .round() as u32)
        .clamp(1, 20_000);
    let max_cycles = u64::from(max_ticks) * DEFAULT_CYCLES_PER_TICK;

    let mut synth = SynthState::new()?;
    let mut channels: Vec<ChannelState> = track
        .channels
        .iter()
        .map(|&(hw_ch, off)| ChannelState::new(hw_ch, track.seq_seg, off))
        .collect();

    let mut simulated_ticks = 0u32;
    let mut idle_ticks = 0u32;
    let mut has_dma_events = false;

    for t in 0..max_ticks {
        let cycle = u64::from(t) * DEFAULT_CYCLES_PER_TICK;
        if synth.events.len() >= PREVIEW_MAX_EVENTS {
            break;
        }
        let mut next_ctrl = 0u8;

        for ch in &mut channels {
            if !ch.active {
                continue;
            }
            // Check active Sound DMA
            if ch.flags & 0x400 != 0 {
                if cycle < ch.dma_end_cycle {
                    next_ctrl |= 0x22;
                    continue;
                }
                // DMA finished
                synth.write_port(cycle, 0x89, 0);
                synth.write_port(cycle, 0x94, 0);
                ch.flags &= 0xe3bf;
                ch.timer = 1;
                ch.off_time = 0;
            }

            if ch.timer > 0 {
                ch.timer -= 1;
            }
            if ch.timer == 0 {
                if ch.flags & 0x200 == 0 && ch.off_time != 0 {
                    ch.timer = ch.off_time;
                    ch.flags |= 0x200;
                } else {
                    fetch_next(
                        rom,
                        &disc.pitch_table,
                        ch,
                        cycle,
                        max_cycles,
                        &mut synth,
                        &mut has_dma_events,
                    );
                    if !ch.active {
                        continue;
                    }
                    if ch.flags & 0x400 != 0 {
                        next_ctrl |= 0x22;
                        continue;
                    }
                }
            }

            if ch.flags & 0x4000 != 0 {
                continue;
            }

            // Vibrato update (`0x073a..0x07ac`)
            if ch.vib_timer > 0 {
                ch.vib_timer -= 1;
                if ch.vib_timer == 0 && ch.vib_seg >= 0x4000 {
                    let mut p = ch.vib_off.wrapping_add(u16::from(ch.vib_idx));
                    let mut d = read_u8_far(rom, ch.vib_seg, p).unwrap_or(0xff);
                    if d == 0xff {
                        ch.vib_idx = 0;
                        p = ch.vib_off;
                        d = read_u8_far(rom, ch.vib_seg, p).unwrap_or(0);
                    }
                    ch.vib_timer = u16::from(d);
                    let delta = read_u8_far(rom, ch.vib_seg, p.wrapping_add(1)).unwrap_or(0) as i8;
                    ch.vib_idx = ch.vib_idx.wrapping_add(2);
                    ch.pitch = ch.pitch.wrapping_add(delta as i16 as u16);
                }
            }

            // Volume envelope update (`0x0f81..0x1180`)
            step_envelope(rom, ch);

            // Load waveform if changed
            if ch.wave_seg >= 0x4000 && (ch.wave_seg, ch.wave_off) != ch.wave_loaded {
                synth.load_wave(cycle, ch.hw_ch, rom, ch.wave_seg, ch.wave_off);
                ch.wave_loaded = (ch.wave_seg, ch.wave_off);
            }

            // Write pitch
            let sweep_on = ch.flags & 0x1000 != 0;
            let write_pitch_now = if sweep_on {
                if ch.flags & 0x2000 != 0 {
                    ch.flags &= !0x2000;
                    ch.flags & 0x200 == 0
                } else {
                    false
                }
            } else {
                ch.flags & 0x200 == 0
            };
            if write_pitch_now {
                synth.write_pitch(cycle, ch.hw_ch, ch.pitch);
            }

            // Compute stereo volume capped by `pan`
            let v = if ch.flags & 0x20 != 0 {
                0
            } else if ch.env_seg >= 0x4000 {
                ch.env_vol & 0x0f
            } else if ch.flags & 0x200 != 0 {
                0
            } else {
                ch.volume >> 4
            };
            let out_l = v.min(ch.pan >> 4);
            let out_r = v.min(ch.pan & 0x0f);
            synth.write_port(cycle, 0x88 + ch.hw_ch, (out_l << 4) | out_r);

            next_ctrl |= 1u8 << ch.hw_ch;
            if ch.flags & 0x40 != 0 {
                next_ctrl |= 0x10u8 << ch.hw_ch;
            }
        }

        synth.write_ctrl(cycle, next_ctrl);
        simulated_ticks = t + 1;

        if channels.iter().all(|c| !c.active) {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        } else {
            idle_ticks = 0;
        }
    }

    if has_dma_events {
        synth.events.sort_by_key(|e| e.cycle);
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

    let pcm = render_cycles(&synth.events, frames, CounterReload::NextPeriod)?;
    pcm.to_wav_bytes()
}

fn fetch_next(
    rom: &[u8],
    pitch_table: &[u16; PITCH_TABLE_LEN],
    ch: &mut ChannelState,
    cycle: u64,
    max_cycles: u64,
    synth: &mut SynthState,
    has_dma_events: &mut bool,
) {
    let mut cmds = 0usize;
    while cmds < MAX_COMMANDS_PER_TICK && ch.active {
        cmds += 1;
        let Some(op) = read_u8_far(rom, ch.seg, ch.pc) else {
            ch.active = false;
            return;
        };

        if op < 0x80 {
            if ch.flags & 0x4000 != 0 {
                ch.pc = ch.pc.wrapping_add(1);
                ch.timer = 1;
                return;
            }
            let note_signed = i32::from(op) + i32::from(ch.transpose);
            let idx = (PITCH_BASE_INDEX as i32 + note_signed)
                .clamp(0, (PITCH_TABLE_LEN - 1) as i32) as usize;
            let base_pitch = pitch_table[idx];
            let pitch = base_pitch.wrapping_add(ch.detune as i16 as u16);

            ch.pc = ch.pc.wrapping_add(1);
            let Some((v1, n1)) = read_vlq(rom, ch.seg, ch.pc) else {
                ch.active = false;
                return;
            };
            ch.pc = ch.pc.wrapping_add(n1);
            let tb = u16::from(ch.timebase.max(1));
            let gate = v1.wrapping_mul(tb);

            let Some((v2, n2)) = read_vlq(rom, ch.seg, ch.pc) else {
                ch.active = false;
                return;
            };
            ch.pc = ch.pc.wrapping_add(n2);
            let off = v2.wrapping_mul(tb);

            if gate & 0xff == 0 && gate == 0 {
                // Rest
                ch.flags |= 0x200;
                ch.timer = off.max(1);
                ch.off_time = 0;
                return;
            }
            ch.flags &= !0x200;
            ch.flags |= 0x2000;
            ch.timer = gate.max(1);
            ch.off_time = off;
            ch.pitch = pitch;

            // Reset vibrato and volume envelope on note-on
            ch.vib_idx = 0;
            ch.vib_timer = ch.vib_delay;
            ch.env_timer = 0;
            ch.env_idx = 0;
            if ch.env_seg >= 0x4000 {
                let st = read_u8_far(rom, ch.env_seg, ch.env_off).unwrap_or(0);
                ch.flags = (ch.flags & 0xffe0) | u16::from(st & 0x1f);
            }
            return;
        }

        match op {
            0xff | 0x9b | 0xa4 => {
                ch.active = false;
                synth.write_port(cycle, 0x88 + ch.hw_ch, 0);
                return;
            }
            0x80 => {
                ch.volume = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0xf0);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x81 => {
                ch.transpose = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0) as i8;
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x82 | 0xa2 => {
                ch.wave_seg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                ch.wave_off = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
            }
            0x83 => {
                ch.detune = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0) as i8;
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x84 => {
                ch.pan = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0xff);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x85 | 0xa0 => {
                if ch.hw_ch == 3 {
                    let val = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                    ch.flags |= 0x840;
                    synth.write_port(cycle, 0x8e, (val & 7) | 0x18);
                }
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x86 | 0xa1 => {
                if ch.hw_ch == 3 {
                    ch.flags &= 0xe3bf;
                }
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x87 => {
                ch.timebase = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(1);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x88 | 0x9e => {
                if ch.hw_ch == 2 {
                    let step = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                    let time = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(2)).unwrap_or(0);
                    ch.flags |= 0x1040;
                    synth.write_port(cycle, 0x8c, step);
                    synth.write_port(cycle, 0x8d, time);
                }
                ch.pc = ch.pc.wrapping_add(3);
            }
            0x89 | 0x9f => {
                if ch.hw_ch == 2 {
                    ch.flags &= 0xe3bf;
                }
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8a => {
                // Pitch bend setup: 1 byte delta + 2 byte seg + 2 byte off
                ch.pc = ch.pc.wrapping_add(6);
            }
            0x8b => {
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8c => {
                let vseg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let voff = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
                if vseg >= 0x4000 {
                    if let Some((delay, n)) = read_vlq(rom, vseg, voff) {
                        ch.vib_seg = vseg;
                        ch.vib_off = voff.wrapping_add(n);
                        ch.vib_delay = delay;
                    }
                }
            }
            0x8d => {
                ch.vib_delay = 0;
                ch.vib_timer = 0;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8e => {
                let eseg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let eoff = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
                ch.env_seg = eseg;
                ch.env_off = eoff;
                ch.env_timer = 0;
                ch.env_idx = 0;
                if eseg >= 0x4000 {
                    let st = read_u8_far(rom, eseg, eoff).unwrap_or(0);
                    ch.flags = (ch.flags & 0xffe0) | u16::from(st & 0x1f);
                }
            }
            0x8f => {
                // Sound DMA PCM on Ch2: seg(2), off(2), len(2), dir(1), loop(1), rate(1)
                let dseg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let doff = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                let dlen = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(5)).unwrap_or(0);
                let rate_idx = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(9)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(10);
                if ch.hw_ch == 1 && dlen > 0 && dseg >= 0x4000 {
                    let rate_hz = DMA_RATES[(rate_idx & 3) as usize];
                    let step = u64::from(CPU_HZ / rate_hz);
                    synth.write_port(cycle, 0x94, 0x0f);
                    synth.write_port(cycle, 0x89, 0x80);
                    let mut c = cycle;
                    let mut p_off = doff;
                    let sample_limit = usize::from(dlen).min(16_384);
                    for _ in 0..sample_limit {
                        if c >= max_cycles || synth.events.len() >= PREVIEW_MAX_EVENTS {
                            break;
                        }
                        if let Some(sample) = read_u8_far(rom, dseg, p_off) {
                            synth.write_port(c, 0x89, sample);
                        }
                        p_off = p_off.wrapping_add(1);
                        c = c.saturating_add(step);
                    }
                    ch.flags |= 0x440;
                    ch.dma_end_cycle = c;
                    *has_dma_events = true;
                    return;
                }
            }
            0x90 | 0xa3 => {
                ch.flags &= !0x20;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x91 => {
                ch.flags |= 0x20;
                ch.off_time = 0;
                ch.vib_delay = 0;
                ch.flags &= 0xffe0;
                ch.pc = ch.pc.wrapping_add(1);
                ch.timer = 1;
                return;
            }
            0x92 => {
                let cseg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let coff = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                let ret_pc = ch.pc.wrapping_add(5);
                if ch.call_depth < MAX_CALL_STACK && cseg >= 0x4000 {
                    ch.call_stack[ch.call_depth] = (ch.seg, ret_pc);
                    ch.call_depth += 1;
                    ch.seg = cseg;
                    ch.pc = coff;
                } else {
                    ch.pc = ret_pc;
                }
            }
            0x93 => {
                if ch.call_depth > 0 {
                    ch.call_depth -= 1;
                    let (rseg, rpc) = ch.call_stack[ch.call_depth];
                    ch.seg = rseg;
                    ch.pc = rpc;
                } else {
                    ch.active = false;
                    return;
                }
            }
            0x94 => {
                let jseg = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let joff = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                if jseg >= 0x4000 {
                    ch.seg = jseg;
                    ch.pc = joff;
                } else {
                    ch.active = false;
                    return;
                }
            }
            0x95 => {
                ch.pc = ch.pc.wrapping_add(1);
                ch.loop_seg = ch.seg;
                ch.loop_pc = ch.pc;
            }
            0x96 => {
                let cnt = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                if cnt == 0 {
                    ch.seg = ch.loop_seg;
                    ch.pc = ch.loop_pc;
                } else if ch.loop_count == 0 {
                    ch.loop_count = cnt;
                    ch.seg = ch.loop_seg;
                    ch.pc = ch.loop_pc;
                } else {
                    ch.loop_count -= 1;
                    if ch.loop_count > 0 {
                        ch.seg = ch.loop_seg;
                        ch.pc = ch.loop_pc;
                    } else {
                        ch.pc = ch.pc.wrapping_add(2);
                    }
                }
            }
            0x97 => {
                ch.flags |= 0x4000;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x98 => {
                ch.flags &= !0x4000;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x99 | 0x9a => {
                ch.pc = ch.pc.wrapping_add(1);
                ch.timer = 1;
                return;
            }
            0x9c => {
                ch.pitch = read_u16_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(ch.pitch);
                ch.pc = ch.pc.wrapping_add(3);
                ch.timer = 1;
                return;
            }
            0x9d => {
                let v = read_u8_far(rom, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                ch.env_vol = v;
                ch.volume = (ch.volume & 0x0f) | (v << 4);
                ch.pc = ch.pc.wrapping_add(2);
                ch.timer = 1;
                return;
            }
            _ => {
                ch.active = false;
                return;
            }
        }
    }
}

/// Step the multi-stage ADSR / table volume envelope (`0x0f81..0x1180`).
fn step_envelope(rom: &[u8], ch: &mut ChannelState) {
    if ch.env_seg < 0x4000 {
        return;
    }
    for _ in 0..8 {
        let state = ch.flags & 0x1f;
        if state == 0 {
            return;
        }
        let max_vol = ch.volume >> 4;
        let ptr = ch.env_off.wrapping_add(u16::from(ch.env_idx));
        match state & 0x1e {
            // Attack (ramp up to max_vol)
            0x00 => {
                if ch.flags & 0x200 != 0 {
                    advance_env_stage(rom, ch, ch.env_vol);
                    continue;
                }
                ch.env_timer -= 1;
                if ch.env_timer > 0 {
                    return;
                }
                if ch.env_timer < 0 {
                    let b = read_u8_far(rom, ch.env_seg, ptr.wrapping_add(1)).unwrap_or(0);
                    let start = b & 0x0f;
                    let rate = b >> 4;
                    if max_vol <= start || rate == 0 {
                        advance_env_stage(rom, ch, max_vol);
                        continue;
                    }
                    ch.env_vol = start;
                    ch.env_timer = i16::from(rate);
                    return;
                }
                // timer == 0: increment volume
                let next_v = ch.env_vol.saturating_add(1);
                if next_v >= max_vol {
                    advance_env_stage(rom, ch, max_vol);
                    continue;
                }
                ch.env_vol = next_v;
                let b = read_u8_far(rom, ch.env_seg, ptr.wrapping_add(1)).unwrap_or(0);
                ch.env_timer = i16::from(b >> 4);
                return;
            }
            // Decay (ramp down to target during note-on)
            0x02 => {
                if ch.flags & 0x200 != 0 {
                    advance_env_stage(rom, ch, ch.env_vol);
                    continue;
                }
                ch.env_timer -= 1;
                if ch.env_timer > 0 {
                    return;
                }
                let b = read_u8_far(rom, ch.env_seg, ptr.wrapping_add(1)).unwrap_or(0);
                let target = b & 0x0f;
                let rate = b >> 4;
                if ch.env_timer < 0 {
                    if ch.env_vol <= target || rate == 0 {
                        advance_env_stage(rom, ch, ch.env_vol.min(target));
                        continue;
                    }
                    ch.env_timer = i16::from(rate);
                    return;
                }
                let next_v = ch.env_vol.saturating_sub(1);
                if next_v <= target {
                    advance_env_stage(rom, ch, target);
                    continue;
                }
                ch.env_vol = next_v;
                ch.env_timer = i16::from(rate);
                return;
            }
            // Release (wait until note-off, then ramp down to target)
            0x04 | 0x06 => {
                if ch.flags & 0x200 == 0 {
                    return;
                }
                ch.env_timer -= 1;
                if ch.env_timer > 0 {
                    return;
                }
                let b = read_u8_far(rom, ch.env_seg, ptr.wrapping_add(1)).unwrap_or(0);
                let target = b & 0x0f;
                let rate = b >> 4;
                if ch.env_timer < 0 {
                    if ch.env_vol <= target || rate == 0 {
                        advance_env_stage(rom, ch, 0);
                        continue;
                    }
                    ch.env_timer = i16::from(rate);
                    return;
                }
                let next_v = ch.env_vol.saturating_sub(1);
                if next_v <= target {
                    advance_env_stage(rom, ch, next_v);
                    continue;
                }
                ch.env_vol = next_v;
                ch.env_timer = i16::from(rate);
                return;
            }
            // Table-driven step envelope (`0x08..0x0e`)
            _ => {
                if ch.flags & 0x200 != 0 {
                    ch.env_vol = 0;
                    ch.flags &= 0xffe0;
                    ch.env_timer = 0;
                    return;
                }
                ch.env_timer -= 1;
                if ch.env_timer > 0 {
                    return;
                }
                if ch.env_timer < 0 {
                    ch.env_idx = ch.env_idx.wrapping_add(1);
                }
                let p2 = ch.env_off.wrapping_add(u16::from(ch.env_idx));
                let val = read_u8_far(rom, ch.env_seg, p2).unwrap_or(0x10);
                if val == 0x10 {
                    ch.flags &= 0xffe0;
                    ch.env_timer = 0;
                    return;
                }
                ch.env_vol = val.min(max_vol);
                ch.env_timer = i16::from(read_u8_far(rom, ch.env_seg, p2.wrapping_add(1)).unwrap_or(1));
                ch.env_idx = ch.env_idx.wrapping_add(2);
                return;
            }
        }
    }
}

fn advance_env_stage(rom: &[u8], ch: &mut ChannelState, vol: u8) {
    let ptr = ch.env_off.wrapping_add(u16::from(ch.env_idx));
    ch.env_timer = 0;
    ch.env_vol = vol;
    let next_st = read_u8_far(rom, ch.env_seg, ptr.wrapping_add(2)).unwrap_or(0);
    ch.flags = (ch.flags & 0xffe0) | u16::from(next_st & 0x1f);
    ch.env_idx = ch.env_idx.wrapping_add(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_dma_psg_rom() -> Vec<u8> {
        // 512 KiB ROM -> linear 0x80000..0xFFFFF maps to 0x00000..0x7FFFF
        let mut rom = vec![0u8; 0x80000];
        // Put pitch table at ROM 0x00000 (seg 0x8000:0x0000)
        rom[0..PITCH_TABLE_PREFIX.len()].copy_from_slice(&PITCH_TABLE_PREFIX);
        for i in 7..PITCH_TABLE_LEN {
            let val = (0x0100 + i * 14).min(0x07f0) as u16;
            rom[i * 2..i * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        // Put launcher at ROM 0x00200 pointing to seg 0x9000, table_off 0x0000, count 1
        let l = 0x200;
        let pre: [u8; 15] = [
            0x80, 0xfe, 0x01, 0x73, 0x4d, 0xb8, 0x00, 0x90, 0x8e, 0xd8, 0x8a, 0xee, 0xbb, 0x00,
            0x00,
        ];
        rom[l..l + 15].copy_from_slice(&pre);
        rom[l + 15..l + 25].copy_from_slice(&LAUNCHER_TAIL);

        // Segment 0x9000 -> ROM offset 0x10000
        let base = 0x10000;
        // Song table entry 0 -> header at 0x0010
        rom[base..base + 2].copy_from_slice(&0x0010u16.to_le_bytes());
        // Song header at 0x0010: ch_mask=0x10 (BGM ch0), prio=1, seq_seg=0x9000, ch0_off=0x0020
        rom[base + 0x10] = 0x10;
        rom[base + 0x11] = 0x01;
        rom[base + 0x12..base + 0x14].copy_from_slice(&0x9000u16.to_le_bytes());
        rom[base + 0x14..base + 0x16].copy_from_slice(&0x0020u16.to_le_bytes());
        // Stream at 0x0020: timebase=1, vol=0xf0, wave=0x9000:0x0040, note 0x18 gate=12 off=2, note 0x1c gate=12 off=2, end
        let stream: [u8; 17] = [
            0x87, 0x01, 0x80, 0xf0, 0x82, 0x00, 0x90, 0x40, 0x00, 0x18, 0x0c, 0x02, 0x1c, 0x0c,
            0x02, 0xff, 0x00,
        ];
        rom[base + 0x20..base + 0x20 + stream.len()].copy_from_slice(&stream);
        // Waveform at 0x0040: 50% square
        rom[base + 0x40..base + 0x48].fill(0xff);
        rom[base + 0x48..base + 0x50].fill(0x00);
        rom
    }

    #[test]
    fn dma_psg_discover_and_render_synthetic() {
        let rom = build_synthetic_dma_psg_rom();
        let disc = discover_dma_psg(&rom).expect("should discover synthetic dma_psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(disc.tracks[0].is_bgm);
        let wav = render_dma_psg_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let peak = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
