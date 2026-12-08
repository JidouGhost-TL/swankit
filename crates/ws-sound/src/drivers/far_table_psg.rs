//! Far-table compact 4-channel PSG sound driver (`sub al, 0xEF` dispatch).
//!
//! Architecture:
//! - 8 virtual slots (4 SFX slots `1..=4`, 4 BGM slots `5..=8`, plus optional
//!   tempo-sync tag `9`) mapped onto WonderSwan PSG channels 1-4, ticked at
//!   VBlank (75 Hz, 40,704 CPU cycles).
//! - Separate CS-resident far-pointer tables `(seg: u16, off: u16)` for BGM and
//!   SFX; each song header is a tagged list of `(tag: 1..=9, rel_off: u16)`
//!   records terminated by `0x00`.
//! - Notes `0x00..=0x5F` + `dur: u8`, rests `0x60..=0x7F` + `dur: u8`, tie
//!   suffix `0xF8`, and 17 control opcodes (`0xEF..=0xFF`) with relative
//!   branches/calls/loops, 16-byte 4-bit waveforms (`0xF6`), volume envelopes
//!   (`0xF7`), pitch LFOs (`0xF5`), pan table (`0xFB`), and Ch4 LFSR noise
//!   (`0xEF`). Pure PSG, no Sound DMA.

use crate::drivers::common::{render_events_to_wav, vblank_max_ticks, PREVIEW_MAX_EVENTS};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use crate::render::{Action, CycleEvent};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// Note-pitch lookup signature:
/// `add bl, [si+3]; add bx, bx; mov ax, cs:[bx + PITCH_TBL]`.
const PITCH_REF_SIG: [u8; 8] = [0x02, 0x5c, 0x03, 0x03, 0xdb, 0x2e, 0x8b, 0x87];

/// Distinctive 8-byte prefix of the 11-bit period table (`0x025D, 0x02AE, 0x02FA, 0x0342`).
const PITCH_PREFIX: [u8; 8] = [0x5d, 0x02, 0xae, 0x02, 0xfa, 0x02, 0x42, 0x03];

/// Default 50% square waveform fallback.
const DEFAULT_WAVE: [u8; 16] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Silence tail in VBlank ticks appended after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX track in a far-table compact PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FarTableTrack {
    pub index: usize,
    pub is_sfx: bool,
    pub seg: u16,
    pub header_offset: usize,
    /// Active `(hw_ch 0..3, stream_offset_within_seg)`.
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for a far-table compact PSG ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FarTablePsgDiscovery {
    pub cs_base: usize,
    pub pitch_tbl_cs: u16,
    pub wave_tbl_cs: u16,
    pub env_tbl_cs: u16,
    pub lfo_tbl_cs: u16,
    pub pan_tbl_cs: Option<u16>,
    pub tracks: Vec<FarTableTrack>,
}

impl FarTablePsgDiscovery {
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
            let (kind, name, estimated_seconds) = if t.is_sfx {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
            } else {
                bgm_num += 1;
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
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

fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn read_cs_u8(rom: &[u8], base: usize, off: u16) -> Option<u8> {
    rom.get(base.checked_add(usize::from(off))?).copied()
}

fn read_cs_u16(rom: &[u8], base: usize, off: u16) -> Option<u16> {
    read_u16_le(rom, base.checked_add(usize::from(off))?)
}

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

fn find_pat_imm16(rom: &[u8], cs_base: usize, fn_cs: u16, pat: &[u8]) -> Option<u16> {
    let start = cs_base.checked_add(usize::from(fn_cs))?;
    let end = start.saturating_add(36).min(rom.len());
    let slice = rom.get(start..end)?;
    let rel = slice.windows(pat.len()).position(|w| w == pat)?;
    read_u16_le(slice, rel + pat.len())
}

/// Auto-detect a far-table compact PSG driver and enumerate its BGM and SFX tracks.
pub fn discover_far_table_psg(rom: &[u8]) -> Result<FarTablePsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for far-table compact PSG driver".into(),
        ));
    }

    let mut scan = 0usize;
    let mut last_err: Option<Error> = None;
    while scan + PITCH_REF_SIG.len() <= rom.len() {
        let Some(rel) = rom[scan..]
            .windows(PITCH_REF_SIG.len())
            .position(|w| w == PITCH_REF_SIG)
        else {
            break;
        };
        let h = scan + rel;
        match discover_far_table_psg_at(rom, h) {
            Ok(disc) => return Ok(disc),
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
        scan = h + 1;
    }

    Err(last_err
        .unwrap_or_else(|| Error::Malformed("far-table compact PSG signature not found".into())))
}

fn discover_far_table_psg_at(rom: &[u8], h: usize) -> Result<FarTablePsgDiscovery> {
    let pitch_tbl_cs = read_u16_le(rom, h + PITCH_REF_SIG.len())
        .ok_or_else(|| Error::Malformed("pitch table offset truncated".into()))?;

    let p_end = (h + 0x120).min(rom.len());
    let pp = rom[h..p_end]
        .windows(PITCH_PREFIX.len())
        .position(|w| w == PITCH_PREFIX)
        .map(|rel| h + rel)
        .ok_or_else(|| Error::Malformed("far-table compact PSG pitch table not found".into()))?;
    let cs_base = pp
        .checked_sub(usize::from(pitch_tbl_cs))
        .ok_or_else(|| Error::Malformed("invalid CS base for far-table compact PSG".into()))?;

    // Find `sub al, 0xef` (`2c ef`) opcode dispatch
    let ef_end = (h + 0x240).min(rom.len());
    let ef = rom[h..ef_end]
        .windows(2)
        .position(|w| w == [0x2c, 0xef])
        .map(|rel| h + rel)
        .ok_or_else(|| Error::Malformed("far-table compact PSG dispatch not found".into()))?;
    let jt_cs = read_u16_le(rom, ef + 11)
        .ok_or_else(|| Error::Malformed("jump table offset truncated".into()))?;
    let jt_rom = cs_base + usize::from(jt_cs);

    let op_f5 = read_u16_le(rom, jt_rom + (0xf5 - 0xef) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;
    let op_f6 = read_u16_le(rom, jt_rom + (0xf6 - 0xef) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;
    let op_f7 = read_u16_le(rom, jt_rom + (0xf7 - 0xef) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;
    let op_fb = read_u16_le(rom, jt_rom + (0xfb - 0xef) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;

    let lfo_tbl_cs = find_pat_imm16(rom, cs_base, op_f5, &[0x8d, 0x1e])
        .ok_or_else(|| Error::Malformed("LFO table reference not found".into()))?;
    let wave_tbl_cs = find_pat_imm16(rom, cs_base, op_f6, &[0x81, 0xc3])
        .ok_or_else(|| Error::Malformed("wave table reference not found".into()))?;
    let env_tbl_cs = find_pat_imm16(rom, cs_base, op_f7, &[0x81, 0xc3])
        .ok_or_else(|| Error::Malformed("envelope table reference not found".into()))?;
    let pan_tbl_cs = find_pat_imm16(rom, cs_base, op_fb, &[0x2e, 0x8a, 0x87]);

    // Locate BGM and SFX far-pointer tables in `cs_base..cs_base+0x100`:
    // `lea di, [SFX_TBL]; jmp +4; lea di, [BGM_TBL]` (`8d 3e <sfx:2> eb 04 8d 3e <bgm:2>`)
    let hdr_slice = rom
        .get(cs_base..cs_base.saturating_add(0x100).min(rom.len()))
        .ok_or_else(|| Error::Malformed("CS base out of bounds".into()))?;
    let (bgm_tbl_cs, sfx_tbl_cs) = hdr_slice
        .windows(10)
        .find_map(|w| {
            if w[0..2] == [0x8d, 0x3e] && w[4..6] == [0xeb, 0x04] && w[6..8] == [0x8d, 0x3e] {
                let sfx = u16::from_le_bytes([w[2], w[3]]);
                let bgm = u16::from_le_bytes([w[8], w[9]]);
                Some((bgm, sfx))
            } else {
                None
            }
        })
        .ok_or_else(|| Error::Malformed("BGM/SFX far-pointer tables not found".into()))?;

    let bgm_count = if sfx_tbl_cs > bgm_tbl_cs {
        usize::from(sfx_tbl_cs - bgm_tbl_cs) / 4
    } else {
        64
    }
    .min(256);

    let mut tracks = Vec::new();
    let mut seen_headers = Vec::new();
    for i in 0..bgm_count {
        let pos = bgm_tbl_cs.wrapping_add((i * 4) as u16);
        let Some(seg) = read_cs_u16(rom, cs_base, pos) else {
            break;
        };
        let Some(off) = read_cs_u16(rom, cs_base, pos.wrapping_add(2)) else {
            break;
        };
        if seg < 0x4000 {
            continue;
        }
        let Some(hdr_rom) = seg_off_to_rom(rom.len(), seg, off) else {
            continue;
        };
        if seen_headers.contains(&hdr_rom) {
            continue;
        }
        if let Some(track) = parse_song_header(rom, i, false, seg, off, hdr_rom) {
            seen_headers.push(hdr_rom);
            tracks.push(track);
        }
    }

    // Also scan up to 64 SFX entries starting at `sfx_tbl_cs`
    for i in 0..64usize {
        let pos = sfx_tbl_cs.wrapping_add((i * 4) as u16);
        let Some(seg) = read_cs_u16(rom, cs_base, pos) else {
            break;
        };
        let Some(off) = read_cs_u16(rom, cs_base, pos.wrapping_add(2)) else {
            break;
        };
        if seg < 0x4000 {
            break;
        }
        let Some(hdr_rom) = seg_off_to_rom(rom.len(), seg, off) else {
            break;
        };
        if seen_headers.contains(&hdr_rom) {
            continue;
        }
        let Some(track) = parse_song_header(rom, i, true, seg, off, hdr_rom) else {
            break;
        };
        seen_headers.push(hdr_rom);
        tracks.push(track);
    }

    if tracks.is_empty() {
        return Err(Error::Malformed(
            "no valid far-table compact PSG tracks found".into(),
        ));
    }

    Ok(FarTablePsgDiscovery {
        cs_base,
        pitch_tbl_cs,
        wave_tbl_cs,
        env_tbl_cs,
        lfo_tbl_cs,
        pan_tbl_cs,
        tracks,
    })
}

fn parse_song_header(
    rom: &[u8],
    index: usize,
    is_sfx: bool,
    seg: u16,
    off: u16,
    hdr_rom: usize,
) -> Option<FarTableTrack> {
    let mut cursor = off;
    let mut channels = Vec::new();
    for _ in 0..10 {
        let tag = read_u8_far(rom, seg, cursor)?;
        cursor = cursor.wrapping_add(1);
        if tag == 0 {
            break;
        }
        if tag > 9 {
            return None;
        }
        let rel = read_u16_far(rom, seg, cursor)?;
        cursor = cursor.wrapping_add(2);
        if tag == 9 {
            // Optional tempo/sync track; skip
            continue;
        }
        let stream_off = cursor.wrapping_add(rel);
        seg_off_to_rom(rom.len(), seg, stream_off)?;
        channels.push(((tag - 1) & 3, stream_off));
    }
    if channels.is_empty() {
        return None;
    }
    let all_empty = channels
        .iter()
        .all(|&(_, s)| matches!(read_u8_far(rom, seg, s), Some(0xfe | 0xff)));
    if all_empty {
        return None;
    }
    Some(FarTableTrack {
        index,
        is_sfx,
        seg,
        header_offset: hdr_rom,
        channels,
    })
}

#[derive(Clone)]
struct ChannelState {
    hw_ch: u8,
    active: bool,
    pc: u16,
    ret_pc: u16,
    loop_pc: u16,
    loop_cnt: u16,
    dur: u8,
    gate_off: u8,
    transpose: i8,
    detune: i16,
    pitch: u16,
    lfo_delta: i16,
    lfo_base: u16,
    lfo_ptr: u16,
    lfo_timer: u8,
    env_base: u16,
    env_ptr: u16,
    env_timer: u8,
    base_vol: u8,
    cur_vol: u8,
    pan_atten: u8,
    wave_ptr_cs: Option<u16>,
    wave_dirty: bool,
    noise_mode: u8,
    noise_dirty: bool,
    tie: bool,
    rest: bool,
    pitch_dirty: bool,
    vol_dirty: bool,
}

impl ChannelState {
    fn new(hw_ch: u8, pc: u16) -> Self {
        Self {
            hw_ch,
            active: true,
            pc,
            ret_pc: 0,
            loop_pc: pc,
            loop_cnt: 0,
            dur: 0,
            gate_off: 0,
            transpose: 0,
            detune: 0,
            pitch: 0,
            lfo_delta: 0,
            lfo_base: 0,
            lfo_ptr: 0,
            lfo_timer: 0,
            env_base: 0,
            env_ptr: 0,
            env_timer: 0,
            base_vol: 15,
            cur_vol: 0,
            pan_atten: 0,
            wave_ptr_cs: None,
            wave_dirty: false,
            noise_mode: 0,
            noise_dirty: false,
            tie: false,
            rest: false,
            pitch_dirty: false,
            vol_dirty: false,
        }
    }
}

/// Synthesize one discovered far-table compact PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_far_table_psg_track_wav(
    rom: &[u8],
    disc: &FarTablePsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "far-table-psg track index",
        value: track_index as u64,
    })?;

    let max_ticks = vblank_max_ticks(max_seconds) as u32;

    let mut wave_ram = [0u8; 64];
    for ch in 0..4 {
        wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_WAVE);
    }

    let mut events = Vec::with_capacity(4096);
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Waves(WaveBank::decode(&wave_ram)?),
    });
    let mut snd_ctrl = 0x0fu8;
    for &(port, value) in &[
        (0x90, 0x0f),
        (0x91, 0x0f),
        (0x88, 0x00),
        (0x89, 0x00),
        (0x8a, 0x00),
        (0x8b, 0x00),
        (0x8e, 0x00),
    ] {
        events.push(CycleEvent {
            cycle: 0,
            action: Action::Write { port, value },
        });
    }

    let mut channels: Vec<ChannelState> = track
        .channels
        .iter()
        .map(|&(hw_ch, pc)| ChannelState::new(hw_ch, pc))
        .collect();

    let mut simulated_ticks = 0u32;
    let mut idle_ticks = 0u32;

    for t in 0..max_ticks {
        let cycle = u64::from(t) * DEFAULT_CYCLES_PER_TICK;
        if events.len() >= PREVIEW_MAX_EVENTS {
            break;
        }

        for ch in &mut channels {
            if !ch.active {
                continue;
            }

            // Phase 1: Fetch commands/note if dur == 0
            if ch.dur == 0 {
                let mut cmds = 0usize;
                while cmds < MAX_COMMANDS_PER_TICK && ch.active {
                    cmds += 1;
                    let Some(op) = read_u8_far(rom, track.seg, ch.pc) else {
                        ch.active = false;
                        break;
                    };
                    ch.pc = ch.pc.wrapping_add(1);

                    if op <= 0x7f {
                        ch.dur = read_u8_far(rom, track.seg, ch.pc).unwrap_or(1);
                        ch.pc = ch.pc.wrapping_add(1);
                        if op > 0x5f {
                            // Rest
                            ch.cur_vol = 0;
                            ch.vol_dirty = true;
                            ch.rest = true;
                        } else {
                            let idx = op.wrapping_add(ch.transpose as u8);
                            let p_off = disc
                                .pitch_tbl_cs
                                .wrapping_add(u16::from(idx).wrapping_mul(2));
                            let base_p = read_cs_u16(rom, disc.cs_base, p_off).unwrap_or(0);
                            ch.pitch = base_p.wrapping_add(ch.detune as u16);
                            ch.vol_dirty = true;
                            ch.pitch_dirty = true;
                            if !ch.tie {
                                ch.rest = false;
                                ch.env_ptr = ch.env_base;
                                ch.env_timer = 0;
                                ch.lfo_ptr = ch.lfo_base;
                                ch.lfo_timer = 0;
                                ch.lfo_delta = 0;
                            }
                            ch.tie = false;
                            if read_u8_far(rom, track.seg, ch.pc) == Some(0xf8) {
                                ch.tie = true;
                                ch.pc = ch.pc.wrapping_add(1);
                            }
                        }
                        break;
                    }

                    match op {
                        0xef => {
                            ch.noise_mode = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.noise_dirty = true;
                        }
                        0xf0 => {
                            let rel = read_u16_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(2).wrapping_add(rel);
                        }
                        0xf1 => {
                            let rel = read_u16_far(rom, track.seg, ch.pc).unwrap_or(0);
                            let ret = ch.pc.wrapping_add(2);
                            ch.ret_pc = ret;
                            ch.pc = ret.wrapping_add(rel);
                        }
                        0xf2 => {
                            if ch.ret_pc != 0 {
                                ch.pc = ch.ret_pc;
                            } else {
                                ch.active = false;
                                break;
                            }
                        }
                        0xf3 => {
                            ch.loop_pc = ch.pc;
                        }
                        0xf4 => {
                            let cnt = read_u8_far(rom, track.seg, ch.pc).unwrap_or(1);
                            ch.pc = ch.pc.wrapping_add(1);
                            if ch.loop_cnt == 0 {
                                ch.loop_cnt = u16::from(cnt);
                            }
                            ch.loop_cnt = ch.loop_cnt.saturating_sub(1);
                            if ch.loop_cnt != 0 {
                                ch.pc = ch.loop_pc;
                            }
                        }
                        0xf5 => {
                            let id = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            let slot = disc.lfo_tbl_cs.wrapping_add(u16::from(id) * 2);
                            let rel = read_cs_u16(rom, disc.cs_base, slot).unwrap_or(0);
                            ch.lfo_base = slot.wrapping_add(2).wrapping_add(rel);
                            ch.wave_dirty = true;
                        }
                        0xf6 => {
                            let id = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.wave_ptr_cs =
                                Some(disc.wave_tbl_cs.wrapping_add(u16::from(id) * 16));
                            ch.wave_dirty = true;
                        }
                        0xf7 => {
                            let id = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            let slot = disc.env_tbl_cs.wrapping_add(u16::from(id) * 2);
                            let rel = read_cs_u16(rom, disc.cs_base, slot).unwrap_or(0);
                            ch.env_base = slot.wrapping_add(2).wrapping_add(rel);
                        }
                        0xf8 => {}
                        0xf9 => {
                            let tr = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0) as i8;
                            ch.pc = ch.pc.wrapping_add(1);
                            if tr == 0 {
                                ch.transpose = 0;
                            } else {
                                ch.transpose = ch.transpose.wrapping_add(tr);
                            }
                        }
                        0xfa => {
                            let d = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0) as i8;
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.detune = i16::from(d);
                        }
                        0xfb => {
                            let p = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0) as i8;
                            ch.pc = ch.pc.wrapping_add(1);
                            if let Some(pan_cs) = disc.pan_tbl_cs {
                                let off = pan_cs.wrapping_add(p as i16 as u16);
                                ch.pan_atten = read_cs_u8(rom, disc.cs_base, off).unwrap_or(0);
                            } else {
                                ch.pan_atten = 0;
                            }
                            ch.vol_dirty = true;
                        }
                        0xfc => {
                            ch.gate_off = read_u8_far(rom, track.seg, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                        }
                        0xfd => {
                            ch.base_vol = read_u8_far(rom, track.seg, ch.pc).unwrap_or(15) & 0x0f;
                            ch.pc = ch.pc.wrapping_add(1);
                        }
                        0xfe | 0xff => {
                            ch.active = false;
                            ch.base_vol = 0;
                            ch.cur_vol = 0;
                            events.push(CycleEvent {
                                cycle,
                                action: Action::Write {
                                    port: 0x88 + ch.hw_ch,
                                    value: 0,
                                },
                            });
                            break;
                        }
                        _ => {}
                    }
                }
            }

            if !ch.active {
                continue;
            }

            // Phase 2: Gate-off, envelope, and LFO
            if ch.dur == ch.gate_off && ch.gate_off != 0 && !ch.tie {
                ch.cur_vol = 0;
                ch.vol_dirty = true;
                ch.rest = true;
            } else if !ch.rest {
                // Volume envelope (`0x07f3`)
                if ch.env_timer > 0 {
                    ch.env_timer -= 1;
                } else if ch.env_ptr != 0 {
                    let step = read_cs_u8(rom, disc.cs_base, ch.env_ptr).unwrap_or(0);
                    if step != 0 {
                        ch.env_timer = step;
                        let atten =
                            read_cs_u8(rom, disc.cs_base, ch.env_ptr.wrapping_add(1)).unwrap_or(0);
                        ch.cur_vol = ch.base_vol.saturating_sub(atten);
                        ch.env_ptr = ch.env_ptr.wrapping_add(2);
                        ch.vol_dirty = true;
                    }
                } else {
                    ch.cur_vol = ch.base_vol;
                    ch.vol_dirty = true;
                }

                // Pitch LFO (`0x0768`)
                if ch.lfo_timer > 0 {
                    ch.lfo_timer -= 1;
                } else if ch.lfo_ptr != 0 {
                    for _ in 0..8 {
                        let step = read_cs_u8(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0);
                        if step == 0 {
                            break;
                        }
                        ch.lfo_ptr = ch.lfo_ptr.wrapping_add(1);
                        if step == 0xf0 {
                            let rel = read_cs_u16(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0);
                            ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2).wrapping_add(rel);
                            continue;
                        }
                        ch.lfo_timer = step;
                        ch.lfo_delta =
                            read_cs_u16(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0) as i16;
                        ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2);
                        ch.pitch_dirty = true;
                        break;
                    }
                }
            }
            ch.dur = ch.dur.saturating_sub(1);

            // Phase 3: Hardware writes (`0x065d`)
            if ch.noise_dirty {
                ch.noise_dirty = false;
                if ch.hw_ch == 3 {
                    if ch.noise_mode == 0 {
                        if snd_ctrl & 0x80 != 0 {
                            snd_ctrl &= !0x80;
                            events.push(CycleEvent {
                                cycle,
                                action: Action::Write {
                                    port: 0x90,
                                    value: snd_ctrl,
                                },
                            });
                        }
                    } else {
                        if snd_ctrl & 0x80 == 0 {
                            snd_ctrl |= 0x80;
                            events.push(CycleEvent {
                                cycle,
                                action: Action::Write {
                                    port: 0x90,
                                    value: snd_ctrl,
                                },
                            });
                        }
                        events.push(CycleEvent {
                            cycle,
                            action: Action::Write {
                                port: 0x8e,
                                value: ((ch.noise_mode - 1) & 7) | 0x18,
                            },
                        });
                    }
                }
            }
            if ch.wave_dirty {
                ch.wave_dirty = false;
                if let Some(w_cs) = ch.wave_ptr_cs {
                    if let Some(pos) = disc.cs_base.checked_add(usize::from(w_cs)) {
                        if let Some(slice) = rom.get(pos..pos + 16) {
                            let base = usize::from(ch.hw_ch) * 16;
                            if wave_ram[base..base + 16] != *slice {
                                wave_ram[base..base + 16].copy_from_slice(slice);
                                if let Ok(wb) = WaveBank::decode(&wave_ram) {
                                    events.push(CycleEvent {
                                        cycle,
                                        action: Action::Waves(wb),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if ch.pitch_dirty {
                ch.pitch_dirty = false;
                let p = ch.pitch.wrapping_add(ch.lfo_delta as u16).min(0x07ff);
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x80 + ch.hw_ch * 2,
                        value: p as u8,
                    },
                });
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x81 + ch.hw_ch * 2,
                        value: (p >> 8) as u8,
                    },
                });
            }
            if ch.vol_dirty {
                ch.vol_dirty = false;
                let out_r = ch.cur_vol.saturating_sub(ch.pan_atten & 0x0f);
                let out_l = ch.cur_vol.saturating_sub(ch.pan_atten >> 4);
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x88 + ch.hw_ch,
                        value: (out_l << 4) | out_r,
                    },
                });
            }
        }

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

    let total_cycles = u64::from(simulated_ticks)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("sound render cycle count overflow".into()))?;
    render_events_to_wav(events, total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_far_table_psg_rom() -> Vec<u8> {
        // 512 KiB ROM -> linear 0x80000..0xFFFFF maps to 0x00000..0x7FFFF
        let mut rom = vec![0u8; 0x80000];
        // Driver at CS base = 0x00000
        // BGM/SFX table loader at 0x0020: lea di, [0x0610]; jmp +4; lea di, [0x0600]
        rom[0x20..0x2a]
            .copy_from_slice(&[0x8d, 0x3e, 0x10, 0x06, 0xeb, 0x04, 0x8d, 0x3e, 0x00, 0x06]);
        // Pitch ref at 0x0100 -> pitch_tbl_cs = 0x0120
        rom[0x100..0x108].copy_from_slice(&PITCH_REF_SIG);
        rom[0x108..0x10a].copy_from_slice(&0x0120u16.to_le_bytes());
        // Pitch table at 0x0120
        rom[0x120..0x128].copy_from_slice(&PITCH_PREFIX);
        for i in 4..96usize {
            let val = (0x0380 + i * 10).min(0x07f0) as u16;
            rom[0x120 + i * 2..0x120 + i * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        // `sub al, 0xef` dispatch at 0x0200 -> jt_cs = 0x0220
        rom[0x200..0x202].copy_from_slice(&[0x2c, 0xef]);
        rom[0x20b..0x20d].copy_from_slice(&0x0220u16.to_le_bytes());
        let jt = 0x0220;
        rom[jt + (0xf5 - 0xef) * 2..jt + (0xf5 - 0xef) * 2 + 2]
            .copy_from_slice(&0x0280u16.to_le_bytes());
        rom[jt + (0xf6 - 0xef) * 2..jt + (0xf6 - 0xef) * 2 + 2]
            .copy_from_slice(&0x0290u16.to_le_bytes());
        rom[jt + (0xf7 - 0xef) * 2..jt + (0xf7 - 0xef) * 2 + 2]
            .copy_from_slice(&0x02a0u16.to_le_bytes());
        rom[jt + (0xfb - 0xef) * 2..jt + (0xfb - 0xef) * 2 + 2]
            .copy_from_slice(&0x02b0u16.to_le_bytes());
        // Handlers referencing lfo=0x0300, wave=0x0320, env=0x0360, pan=0x0380
        rom[0x280..0x284].copy_from_slice(&[0x8d, 0x1e, 0x00, 0x03]);
        rom[0x290..0x294].copy_from_slice(&[0x81, 0xc3, 0x20, 0x03]);
        rom[0x2a0..0x2a4].copy_from_slice(&[0x81, 0xc3, 0x60, 0x03]);
        rom[0x2b0..0x2b5].copy_from_slice(&[0x2e, 0x8a, 0x87, 0x80, 0x03]);

        // LFO 0 at 0x0302 (rel 0): [0]
        rom[0x300..0x302].copy_from_slice(&0u16.to_le_bytes());
        // Wave 0 at 0x0320: 50% square
        rom[0x320..0x328].fill(0xff);
        rom[0x328..0x330].fill(0x00);
        // Env 0 at 0x0362 (rel 0): [10, 0, 0] (10 ticks, 0 attenuation)
        rom[0x360..0x362].copy_from_slice(&0u16.to_le_bytes());
        rom[0x362..0x365].copy_from_slice(&[10, 0, 0]);

        // BGM table at 0x0600 -> 1 entry: seg=0x9000, off=0x0000 (ROM 0x10000)
        rom[0x600..0x602].copy_from_slice(&0x9000u16.to_le_bytes());
        rom[0x602..0x604].copy_from_slice(&0x0000u16.to_le_bytes());
        // Song header at ROM 0x10000: tag 5 (BGM ch0), rel +1 (points to 0x0004), tag 0
        rom[0x10000..0x10004].copy_from_slice(&[0x05, 0x01, 0x00, 0x00]);
        // Stream at 0x10004: wave 0, env 0, vol 15, note 0x20 dur 12, note 0x24 dur 12, end
        let stream: [u8; 11] = [0xf6, 0x00, 0xf7, 0x00, 0xfd, 0x0f, 0x20, 12, 0x24, 12, 0xff];
        rom[0x10004..0x10004 + stream.len()].copy_from_slice(&stream);
        rom
    }

    #[test]
    fn far_table_psg_discover_and_render_synthetic() {
        let rom = build_synthetic_far_table_psg_rom();
        let disc = discover_far_table_psg(&rom).expect("should discover synthetic far_table_psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(!disc.tracks[0].is_sfx);
        let wav = render_far_table_psg_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let peak = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
