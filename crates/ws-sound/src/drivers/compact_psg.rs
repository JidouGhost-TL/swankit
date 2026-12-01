//! Compact 4-channel PSG sound driver discovery and bounded preview synthesis.
//!
//! Architecture:
//! - Pure 4-channel WonderSwan PSG (channels 1-3 wavetable, channel 4 LFSR
//!   noise; no Sound DMA, no channel-2 PCM voice).
//! - Ticked once per WonderSwan VBlank (~75.47 Hz) with a 4/5 duration-decrement
//!   prescaler (~60.38 Hz effective sequencer rate).
//! - Supports both in-segment relative song tables and multi-segment `(seg, idx)`
//!   song tables, with per-channel wavetable, volume envelope, pitch envelope,
//!   stereo pan, detune, counted loop, and 1-level subroutine call opcodes.

use crate::hardware::{CPU_HZ, OUTPUT_HZ};
use crate::preview::{
    clamp_render_seconds, DiscoveredTrack, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS,
    PREVIEW_MAX_EVENTS,
};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// Hardware-init signature prefix:
/// `xor al,al; out 90h,al; xor al,al; out 88h,al; out 89h,al; out 8ah,al; out 8bh,al; mov al,<out>; out 91h,al; mov al,18h; out 8eh,al`
const INIT_PREFIX_A: [u8; 14] = [
    0x32, 0xc0, 0xe6, 0x90, 0x32, 0xc0, 0xe6, 0x88, 0xe6, 0x89, 0xe6, 0x8a, 0xe6, 0x8b,
];
const INIT_SUFFIX_B: [u8; 6] = [0xe6, 0x91, 0xb0, 0x18, 0xe6, 0x8e];

/// Opcode jump-table dispatch signature:
/// `sub al, 0e0h; xor ah, ah; add ax, ax; mov bp, ax; mov bp, cs:[bp + jt]; jmp bp`
const JT_DISPATCH_SIG: [u8; 11] = [
    0x2c, 0xe0, 0x32, 0xe4, 0x03, 0xc0, 0x8b, 0xe8, 0x2e, 0x8b, 0xae,
];

/// Pitch-table load signature: `and cx, 0fh; add cx, cx; mov bp, <pitch_off>`.
const PITCH_REF_SIG: [u8; 7] = [0x81, 0xe1, 0x0f, 0x00, 0x03, 0xc9, 0xbd];

/// Wave-copy segment-setup signature immediately following `mov si, cs:[si + wave_off]`.
const WAVE_COPY_SIG: [u8; 7] = [0x8c, 0xc8, 0x8e, 0xd8, 0xb8, 0x04, 0x00];

/// Multi-segment song-table lookup signature:
/// `xor ah, ah; add ax, ax; add ax, ax; mov bx, ax; mov si, <song_tbl>`.
const MULTI_SONG_SIG: [u8; 9] = [0x32, 0xe4, 0x03, 0xc0, 0x03, 0xc0, 0x8b, 0xd8, 0xbe];

/// In-segment song-table lookup signature:
/// `xor ah, ah; add ax, ax; mov bx, ax; mov si, <song_base>; mov bx, cs:[bx+si]; add bx, si`.
const INSEG_SONG_SIG: [u8; 7] = [0x32, 0xe4, 0x03, 0xc0, 0x8b, 0xd8, 0xbe];

const MAX_TRACKS: usize = 256;
const MAX_COMMANDS_PER_TICK: usize = 256;
const MAX_VALIDATE_BYTES: usize = 2048;
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered song or sound-effect entry in a compact PSG bank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactPsgTrack {
    pub song_index: u16,
    /// File offset of the 64 KiB segment containing this track's sequences.
    pub seq_seg_file_offset: usize,
    /// File offset of the 12-byte 4-channel header.
    pub header_file_offset: usize,
    /// Per-channel stream offsets within `seq_seg_file_offset` (`None` = inactive).
    pub channel_offsets: [Option<u16>; 4],
    /// Whether any channel contains a backward `0xFA` loop jump.
    pub has_loop: bool,
}

/// Complete static discovery result for one compact PSG driver image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactPsgDiscovery {
    pub driver_seg_file_offset: usize,
    pub data_segment: u16,
    pub pitch_off: u16,
    pub pan_off: u16,
    pub venv_off: u16,
    pub penv_off: u16,
    pub wave_off: u16,
    pub tracks: Vec<CompactPsgTrack>,
}

impl CompactPsgDiscovery {
    /// Convert discovered tracks into shared `preview::DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let channels: Vec<u8> = t
                .channel_offsets
                .iter()
                .enumerate()
                .filter_map(|(c, opt)| opt.map(|_| c as u8))
                .collect();
            let is_sfx = !t.has_loop && channels.len() <= 1;
            let (kind, name, estimated_seconds) = if is_sfx {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 2.5f32)
            } else {
                bgm_num += 1;
                let est = if t.has_loop { 30.0f32 } else { 10.0f32 };
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), est)
            };
            let track_count = channels.len().max(1) as u16;
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: t.header_file_offset,
                first_track: t.song_index,
                track_count,
                channels,
                estimated_seconds,
                kind,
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

fn linear_seg_to_file_offset(rom_len: usize, seg: u16) -> Option<usize> {
    if seg < 0x4000 {
        return None;
    }
    let tail = (0x10000usize - usize::from(seg)) << 4;
    let off = rom_len.checked_sub(tail)?;
    (off < rom_len).then_some(off)
}

fn find_init_sig(rom: &[u8]) -> Option<usize> {
    let mut start = 0usize;
    while start + 22 <= rom.len() {
        let rel = find_subslice(&rom[start..], &INIT_PREFIX_A)?;
        let pos = start + rel;
        if pos + 22 <= rom.len()
            && rom[pos + 14] == 0xb0
            && rom[pos + 16..pos + 22] == INIT_SUFFIX_B
        {
            return Some(pos);
        }
        start = pos + 1;
    }
    None
}

/// Inspect a channel stream to confirm it contains at least one audible (non-rest)
/// note and detect whether it has a backward loop jump (`0xFA`).
fn probe_channel_stream(
    drv_seg: &[u8],
    pitch_off: u16,
    seq_seg: &[u8],
    start_off: u16,
) -> Option<bool> {
    let mut pc = start_off;
    let mut octave = 0u8;
    let mut has_audible_note = false;
    let mut has_backward_loop = false;
    let mut steps = 0usize;
    while steps < MAX_VALIDATE_BYTES {
        steps += 1;
        let &op = seq_seg.get(usize::from(pc))?;
        if op == 0xff {
            break;
        }
        if op & 0x80 == 0 {
            let note = op & 0x0f;
            let pt_idx = usize::from(octave).saturating_mul(16) + usize::from(note);
            let period = read_u16_le(drv_seg, usize::from(pitch_off) + pt_idx * 2).unwrap_or(0);
            pc = pc.wrapping_add(1);
            let dur = if op & 0x10 != 0 {
                let d = *seq_seg.get(usize::from(pc))?;
                pc = pc.wrapping_add(1);
                d
            } else {
                1
            };
            if period != 0 && dur != 0 {
                has_audible_note = true;
            }
            continue;
        }
        match op & 0xf0 {
            0x80 => pc = pc.wrapping_add(1),
            0x90 => {
                octave = (op & 0x0f).wrapping_sub(1);
                pc = pc.wrapping_add(1);
            }
            _ => match op {
                0xe0 => pc = pc.wrapping_add(3),
                0xe1 | 0xe7 | 0xe8 | 0xe9 | 0xeb | 0xf0 | 0xf8 | 0xfe => {
                    pc = pc.wrapping_add(1);
                }
                0xe3 | 0xe4 | 0xe5 | 0xe6 | 0xea | 0xec | 0xed | 0xee | 0xef | 0xf1 | 0xf4
                | 0xfb | 0xfc | 0xfd => {
                    pc = pc.wrapping_add(2);
                }
                0xf9 => {
                    let rel = read_u16_le(seq_seg, usize::from(pc.wrapping_add(1)))? as i16;
                    let target = pc.wrapping_add(rel as u16);
                    if usize::from(target) >= seq_seg.len() {
                        return None;
                    }
                    pc = pc.wrapping_add(3);
                }
                0xfa => {
                    let rel = read_u16_le(seq_seg, usize::from(pc.wrapping_add(1)))? as i16;
                    if rel < 0 {
                        has_backward_loop = true;
                        break;
                    }
                    let target = pc.wrapping_add(rel as u16);
                    if usize::from(target) >= seq_seg.len() {
                        return None;
                    }
                    pc = target;
                }
                // Halt / invalid opcodes
                _ => return None,
            },
        }
    }
    has_audible_note.then_some(has_backward_loop)
}

/// Auto-detect a compact 4-channel PSG sound driver in `rom` and enumerate all
/// playable tracks.
pub fn discover_compact_psg(rom: &[u8]) -> Result<CompactPsgDiscovery> {
    if rom.len() < 0x1000 {
        return Err(Error::Unsupported("ROM too small for compact PSG driver".into()));
    }
    let init_pos = find_init_sig(rom)
        .ok_or_else(|| Error::Unsupported("compact PSG init signature not found".into()))?;

    let win_start = init_pos.saturating_sub(0x40);
    let win_end = init_pos.saturating_add(0x900).min(rom.len());
    let win = &rom[win_start..win_end];

    // Locate opcode jump-table dispatch to compute the driver segment's file origin.
    let jt_rel = find_subslice(win, &JT_DISPATCH_SIG)
        .ok_or_else(|| Error::Unsupported("compact PSG jump-table dispatch not found".into()))?;
    if jt_rel + 15 > win.len() || win[jt_rel + 13] != 0xff || win[jt_rel + 14] != 0xe5 {
        return Err(Error::Unsupported(
            "compact PSG jump-table dispatch malformed".into(),
        ));
    }
    let jt_off = read_u16_le(win, jt_rel + 11)
        .ok_or_else(|| Error::Malformed("truncated compact PSG jump-table offset".into()))?;
    let jt_file_pos = win_start + jt_rel + 15;
    let driver_seg_file_offset = jt_file_pos
        .checked_sub(usize::from(jt_off))
        .ok_or_else(|| Error::Malformed("compact PSG segment origin underflow".into()))?;

    let pitch_rel = find_subslice(win, &PITCH_REF_SIG)
        .ok_or_else(|| Error::Unsupported("compact PSG pitch-table reference not found".into()))?;
    let pitch_off = read_u16_le(win, pitch_rel + 7)
        .ok_or_else(|| Error::Malformed("truncated compact PSG pitch offset".into()))?;

    let pan_rel = find_subslice(win, &[0x2e, 0x8a, 0x86])
        .ok_or_else(|| Error::Unsupported("compact PSG pan-table reference not found".into()))?;
    let pan_off = read_u16_le(win, pan_rel + 3)
        .ok_or_else(|| Error::Malformed("truncated compact PSG pan offset".into()))?;

    let ve_rel = find_subslice(win, &[0x89, 0x6c, 0x14])
        .filter(|&p| p >= 5 && win[p - 5] == 0x2e && win[p - 4] == 0x8b && win[p - 3] == 0xae)
        .ok_or_else(|| Error::Unsupported("compact PSG volume-env table not found".into()))?;
    let venv_off = read_u16_le(win, ve_rel - 2)
        .ok_or_else(|| Error::Malformed("truncated compact PSG volume-env offset".into()))?;

    let pe_rel = find_subslice(win, &[0x89, 0x6c, 0x1a])
        .filter(|&p| p >= 5 && win[p - 5] == 0x2e && win[p - 4] == 0x8b && win[p - 3] == 0xae)
        .ok_or_else(|| Error::Unsupported("compact PSG pitch-env table not found".into()))?;
    let penv_off = read_u16_le(win, pe_rel - 2)
        .ok_or_else(|| Error::Malformed("truncated compact PSG pitch-env offset".into()))?;

    let wv_rel = find_subslice(win, &WAVE_COPY_SIG)
        .filter(|&p| p >= 5 && win[p - 5] == 0x2e && win[p - 4] == 0x8b && win[p - 3] == 0xb4)
        .ok_or_else(|| Error::Unsupported("compact PSG wave table not found".into()))?;
    let wave_off = read_u16_le(win, wv_rel - 2)
        .ok_or_else(|| Error::Malformed("truncated compact PSG wave offset".into()))?;

    let drv_end = driver_seg_file_offset.saturating_add(0x10000).min(rom.len());
    let drv_seg = &rom[driver_seg_file_offset..drv_end];

    let mut tracks = Vec::new();
    let mut data_segment = 0u16;

    if let Some(st_rel) = find_subslice(win, &MULTI_SONG_SIG) {
        let song_tbl_off = read_u16_le(win, st_rel + 9)
            .ok_or_else(|| Error::Malformed("truncated compact PSG song table offset".into()))?;
        let table_bytes = usize::from(pitch_off).saturating_sub(usize::from(song_tbl_off));
        let count = (table_bytes / 4).min(MAX_TRACKS);
        for i in 0..count {
            let entry_off = usize::from(song_tbl_off) + i * 4;
            let Some(seg) = read_u16_le(drv_seg, entry_off) else {
                break;
            };
            let Some(idx) = read_u16_le(drv_seg, entry_off + 2) else {
                break;
            };
            let Some(seq_seg_off) = linear_seg_to_file_offset(rom.len(), seg) else {
                continue;
            };
            if data_segment == 0 {
                data_segment = seg;
            }
            let seq_end = seq_seg_off.saturating_add(0x10000).min(rom.len());
            let seq_seg = &rom[seq_seg_off..seq_end];
            let Some(hdr_off) = read_u16_le(seq_seg, usize::from(idx).saturating_mul(2)) else {
                continue;
            };
            if usize::from(hdr_off).saturating_add(12) > seq_seg.len() {
                continue;
            }
            let mut ch_offs = [None; 4];
            let mut any_valid = false;
            let mut has_loop = false;
            for (ch, slot) in ch_offs.iter_mut().enumerate() {
                let p = usize::from(hdr_off) + ch * 3;
                let prio = seq_seg[p];
                let ch_ptr = u16::from_le_bytes([seq_seg[p + 1], seq_seg[p + 2]]);
                if prio != 0 {
                    if let Some(looped) = probe_channel_stream(drv_seg, pitch_off, seq_seg, ch_ptr) {
                        *slot = Some(ch_ptr);
                        any_valid = true;
                        has_loop |= looped;
                    }
                }
            }
            if any_valid {
                tracks.push(CompactPsgTrack {
                    song_index: i as u16,
                    seq_seg_file_offset: seq_seg_off,
                    header_file_offset: seq_seg_off.saturating_add(usize::from(hdr_off)),
                    channel_offsets: ch_offs,
                    has_loop,
                });
            }
        }
    } else if let Some(sb_rel) = find_subslice(win, &INSEG_SONG_SIG) {
        let song_base = read_u16_le(win, sb_rel + 7)
            .ok_or_else(|| Error::Malformed("truncated compact PSG song base offset".into()))?;
        let first_rel = read_u16_le(drv_seg, usize::from(song_base))
            .ok_or_else(|| Error::Malformed("truncated compact PSG in-segment table".into()))?;
        let count = (usize::from(first_rel) / 2).min(MAX_TRACKS);
        for i in 0..count {
            let Some(rel) = read_u16_le(drv_seg, usize::from(song_base) + i * 2) else {
                break;
            };
            if rel == 0 {
                continue;
            }
            let hdr_off = song_base.wrapping_add(rel);
            if usize::from(hdr_off).saturating_add(12) > drv_seg.len() {
                continue;
            }
            let mut ch_offs = [None; 4];
            let mut any_valid = false;
            let mut has_loop = false;
            for (ch, slot) in ch_offs.iter_mut().enumerate() {
                let p = usize::from(hdr_off) + ch * 3;
                let prio = drv_seg[p];
                let ch_rel = u16::from_le_bytes([drv_seg[p + 1], drv_seg[p + 2]]);
                if prio != 0 {
                    let ch_ptr = song_base.wrapping_add(ch_rel);
                    if let Some(looped) = probe_channel_stream(drv_seg, pitch_off, drv_seg, ch_ptr) {
                        *slot = Some(ch_ptr);
                        any_valid = true;
                        has_loop |= looped;
                    }
                }
            }
            if any_valid {
                tracks.push(CompactPsgTrack {
                    song_index: i as u16,
                    seq_seg_file_offset: driver_seg_file_offset,
                    header_file_offset: driver_seg_file_offset.saturating_add(usize::from(hdr_off)),
                    channel_offsets: ch_offs,
                    has_loop,
                });
            }
        }
    } else {
        return Err(Error::Unsupported(
            "compact PSG song table reference not found".into(),
        ));
    }

    if tracks.is_empty() {
        return Err(Error::Malformed(
            "compact PSG driver discovered with zero playable tracks".into(),
        ));
    }

    Ok(CompactPsgDiscovery {
        driver_seg_file_offset,
        data_segment,
        pitch_off,
        pan_off,
        venv_off,
        penv_off,
        wave_off,
        tracks,
    })
}

#[derive(Debug, Clone, Copy)]
struct CompactChannel {
    active: bool,
    pc: u16,
    dur: u8,
    default_dur: u8,
    octave: u8,
    base_pitch: u16,
    detune: i8,
    pan: i8,
    wave_id: u8,
    loaded_wave: Option<u8>,
    tie: bool,
    stop_pending: bool,
    loop_count: u8,
    loop_addr: u16,
    ret_addr: u16,
    venv_start: u16,
    venv_ptr: u16,
    venv_timer: u8,
    penv_start: u16,
    penv_ptr: u16,
    penv_timer: u8,
    penv_delta: i8,
}

impl CompactChannel {
    fn new(start_pc: Option<u16>, default_venv: u16, default_penv: u16) -> Self {
        Self {
            active: start_pc.is_some(),
            pc: start_pc.unwrap_or(0),
            dur: 0,
            default_dur: 1,
            octave: 0,
            base_pitch: 0,
            detune: 0,
            pan: 0,
            wave_id: 0,
            loaded_wave: None,
            tie: false,
            stop_pending: false,
            loop_count: 0,
            loop_addr: 0,
            ret_addr: 0,
            venv_start: default_venv,
            venv_ptr: default_venv,
            venv_timer: 0,
            penv_start: default_penv,
            penv_ptr: default_penv,
            penv_timer: 0,
            penv_delta: 0,
        }
    }
}

/// Synthesize one discovered compact PSG track into a bounded 16-bit stereo
/// 24 kHz PCM WAV buffer.
pub fn render_compact_psg_track_wav(
    rom: &[u8],
    disc: &CompactPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;

    let drv_end = disc
        .driver_seg_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let drv_seg = rom
        .get(disc.driver_seg_file_offset..drv_end)
        .ok_or_else(|| Error::Malformed("compact PSG driver segment out of bounds".into()))?;
    let seq_end = track
        .seq_seg_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seq_seg = rom
        .get(track.seq_seg_file_offset..seq_end)
        .ok_or_else(|| Error::Malformed("compact PSG sequence segment out of bounds".into()))?;

    let seconds = clamp_render_seconds(max_seconds);
    let max_ticks = (((f64::from(seconds) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64)
        .round() as u32)
        .clamp(1, 20_000);

    let default_venv = read_u16_le(drv_seg, usize::from(disc.venv_off)).unwrap_or(0);
    let default_penv = read_u16_le(drv_seg, usize::from(disc.penv_off)).unwrap_or(0);

    let mut channels = [
        CompactChannel::new(track.channel_offsets[0], default_venv, default_penv),
        CompactChannel::new(track.channel_offsets[1], default_venv, default_penv),
        CompactChannel::new(track.channel_offsets[2], default_venv, default_penv),
        CompactChannel::new(track.channel_offsets[3], default_venv, default_penv),
    ];

    let mut wave_ram = [0u8; 64];
    if let Some(w0_off) = read_u16_le(drv_seg, usize::from(disc.wave_off)) {
        if let Some(w0) = drv_seg.get(usize::from(w0_off)..usize::from(w0_off) + 16) {
            for ch in 0..4 {
                wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(w0);
            }
        }
    }

    let mut events = Vec::with_capacity(4096);
    for (port, value) in [
        (0x90u8, 0x00u8),
        (0x88, 0x00),
        (0x89, 0x00),
        (0x8a, 0x00),
        (0x8b, 0x00),
        (0x91, 0x0f),
        (0x8e, 0x18),
        (0x8f, 0x01),
    ] {
        events.push(CycleEvent {
            cycle: 0,
            action: Action::Write { port, value },
        });
    }
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Waves(WaveBank::decode(&wave_ram)?),
    });
    events.push(CycleEvent {
        cycle: 0,
        action: Action::Write {
            port: 0x90,
            value: 0x8f,
        },
    });

    let mut frame_skip = 0u8;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0u32;

    for tick in 0..max_ticks {
        if events.len() >= PREVIEW_MAX_EVENTS {
            break;
        }
        let cycle = u64::from(tick).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        frame_skip = (frame_skip + 1) % 5;

        for (ch_idx, ch) in channels.iter_mut().enumerate() {
            if !ch.active {
                continue;
            }
            if ch.dur == 0 {
                if ch.stop_pending {
                    ch.stop_pending = false;
                    ch.active = false;
                    events.push(CycleEvent {
                        cycle,
                        action: Action::Write {
                            port: 0x88 + ch_idx as u8,
                            value: 0,
                        },
                    });
                    continue;
                }
                let mut cmds = 0usize;
                let mut hit_end = false;
                while cmds < MAX_COMMANDS_PER_TICK {
                    cmds += 1;
                    let Some(&op) = seq_seg.get(usize::from(ch.pc)) else {
                        ch.active = false;
                        hit_end = true;
                        break;
                    };
                    if op == 0xff {
                        ch.active = false;
                        hit_end = true;
                        break;
                    }
                    if op & 0x80 == 0 {
                        let note = op & 0x0f;
                        ch.pc = ch.pc.wrapping_add(1);
                        if op & 0x10 != 0 {
                            ch.dur = seq_seg.get(usize::from(ch.pc)).copied().unwrap_or(1);
                            ch.pc = ch.pc.wrapping_add(1);
                        } else {
                            ch.dur = ch.default_dur;
                        }
                        let pt_idx =
                            usize::from(ch.octave).saturating_mul(16) + usize::from(note);
                        ch.base_pitch =
                            read_u16_le(drv_seg, usize::from(disc.pitch_off) + pt_idx * 2)
                                .unwrap_or(0);
                        if !ch.tie {
                            ch.venv_ptr = ch.venv_start;
                            ch.venv_timer = 0;
                            ch.penv_ptr = ch.penv_start;
                            ch.penv_timer = 0;
                        }
                        ch.tie = false;
                        break;
                    }
                    match op & 0xf0 {
                        0x80 => ch.pc = ch.pc.wrapping_add(1),
                        0x90 => {
                            ch.octave = (op & 0x0f).wrapping_sub(1);
                            ch.pc = ch.pc.wrapping_add(1);
                        }
                        _ => match op {
                            0xe0 => ch.pc = ch.pc.wrapping_add(3),
                            0xe1 | 0xe7 | 0xe8 | 0xe9 => ch.pc = ch.pc.wrapping_add(1),
                            0xe3 | 0xe4 | 0xe5 | 0xe6 | 0xed | 0xee | 0xf1 => {
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xea => {
                                ch.wave_id =
                                    seq_seg.get(usize::from(ch.pc.wrapping_add(1))).copied().unwrap_or(0);
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xeb => {
                                ch.pc = ch.pc.wrapping_add(1);
                                if ch.loop_count != 0 {
                                    ch.loop_count -= 1;
                                    ch.pc = ch.loop_addr;
                                }
                            }
                            0xec => {
                                ch.loop_count =
                                    seq_seg.get(usize::from(ch.pc.wrapping_add(1))).copied().unwrap_or(0);
                                ch.pc = ch.pc.wrapping_add(2);
                                ch.loop_addr = ch.pc;
                            }
                            0xef => {
                                ch.detune = seq_seg
                                    .get(usize::from(ch.pc.wrapping_add(1)))
                                    .copied()
                                    .unwrap_or(0) as i8;
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xf0 => {
                                ch.stop_pending = true;
                                ch.pc = ch.pc.wrapping_add(1);
                            }
                            0xf4 => {
                                ch.pan = seq_seg
                                    .get(usize::from(ch.pc.wrapping_add(1)))
                                    .copied()
                                    .unwrap_or(0) as i8;
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xf8 => {
                                ch.pc = ch.ret_addr.wrapping_add(3);
                            }
                            0xf9 => {
                                let rel = read_u16_le(seq_seg, usize::from(ch.pc.wrapping_add(1)))
                                    .unwrap_or(3) as i16;
                                ch.ret_addr = ch.pc;
                                ch.pc = ch.pc.wrapping_add(rel as u16);
                            }
                            0xfa => {
                                let rel = read_u16_le(seq_seg, usize::from(ch.pc.wrapping_add(1)))
                                    .unwrap_or(3) as i16;
                                ch.pc = ch.pc.wrapping_add(rel as u16);
                            }
                            0xfb => {
                                let id =
                                    seq_seg.get(usize::from(ch.pc.wrapping_add(1))).copied().unwrap_or(0);
                                let ptr = read_u16_le(
                                    drv_seg,
                                    usize::from(disc.penv_off) + usize::from(id) * 2,
                                )
                                .unwrap_or(default_penv);
                                ch.penv_start = ptr;
                                ch.penv_ptr = ptr;
                                ch.penv_timer = 0;
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xfc => {
                                let id =
                                    seq_seg.get(usize::from(ch.pc.wrapping_add(1))).copied().unwrap_or(0);
                                let ptr = read_u16_le(
                                    drv_seg,
                                    usize::from(disc.venv_off) + usize::from(id) * 2,
                                )
                                .unwrap_or(default_venv);
                                ch.venv_start = ptr;
                                ch.venv_ptr = ptr;
                                ch.venv_timer = 0;
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xfd => {
                                ch.default_dur =
                                    seq_seg.get(usize::from(ch.pc.wrapping_add(1))).copied().unwrap_or(1);
                                ch.pc = ch.pc.wrapping_add(2);
                            }
                            0xfe => {
                                ch.tie = true;
                                ch.pc = ch.pc.wrapping_add(1);
                            }
                            _ => {
                                ch.active = false;
                                hit_end = true;
                                break;
                            }
                        },
                    }
                }
                if hit_end {
                    events.push(CycleEvent {
                        cycle,
                        action: Action::Write {
                            port: 0x88 + ch_idx as u8,
                            value: 0,
                        },
                    });
                    continue;
                }
            }

            if ch.base_pitch == 0 {
                ch.venv_timer = 0xff;
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x88 + ch_idx as u8,
                        value: 0,
                    },
                });
            } else {
                // Reload channel waveform if changed.
                if ch.loaded_wave != Some(ch.wave_id) {
                    if let Some(w_off) = read_u16_le(
                        drv_seg,
                        usize::from(disc.wave_off) + usize::from(ch.wave_id) * 2,
                    ) {
                        if let Some(w_bytes) =
                            drv_seg.get(usize::from(w_off)..usize::from(w_off) + 16)
                        {
                            wave_ram[ch_idx * 16..(ch_idx + 1) * 16].copy_from_slice(w_bytes);
                            if let Ok(bank) = WaveBank::decode(&wave_ram) {
                                events.push(CycleEvent {
                                    cycle,
                                    action: Action::Waves(bank),
                                });
                            }
                        }
                    }
                    ch.loaded_wave = Some(ch.wave_id);
                }

                // Step pitch envelope.
                if ch.penv_timer == 0 {
                    if let Some(&delta) = drv_seg.get(usize::from(ch.penv_ptr)) {
                        let count = drv_seg
                            .get(usize::from(ch.penv_ptr.wrapping_add(1)))
                            .copied()
                            .unwrap_or(0xff);
                        ch.penv_delta = delta as i8;
                        ch.penv_timer = count;
                        if count != 0xff {
                            ch.penv_ptr = ch.penv_ptr.wrapping_add(2);
                        }
                    }
                }
                if ch.penv_timer != 0xff {
                    ch.penv_timer = ch.penv_timer.wrapping_sub(1);
                }

                let freq = ch
                    .base_pitch
                    .wrapping_add(i16::from(ch.detune) as u16)
                    .wrapping_add(i16::from(ch.penv_delta) as u16)
                    & 0x07ff;
                let freq_port = 0x80 + (ch_idx as u8) * 2;
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: freq_port,
                        value: (freq & 0xff) as u8,
                    },
                });
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: freq_port + 1,
                        value: (freq >> 8) as u8,
                    },
                });

                // Step volume envelope & stereo pan.
                if ch.venv_timer == 0 {
                    if let Some(&vol_lr) = drv_seg.get(usize::from(ch.venv_ptr)) {
                        let count = drv_seg
                            .get(usize::from(ch.venv_ptr.wrapping_add(1)))
                            .copied()
                            .unwrap_or(0xff);
                        ch.venv_timer = count;
                        if count != 0xff {
                            ch.venv_ptr = ch.venv_ptr.wrapping_add(2);
                        }
                        let pan_idx = (i16::from(ch.pan) + 2).clamp(0, 4) as usize;
                        let pan_l = drv_seg
                            .get(usize::from(disc.pan_off) + pan_idx * 2)
                            .copied()
                            .unwrap_or(0x40);
                        let pan_r = drv_seg
                            .get(usize::from(disc.pan_off) + pan_idx * 2 + 1)
                            .copied()
                            .unwrap_or(0x40);
                        let vl = (((u16::from(vol_lr >> 4) * u16::from(pan_l)) >> 7) as u8) & 0x0f;
                        let vr =
                            (((u16::from(vol_lr & 0x0f) * u16::from(pan_r)) >> 7) as u8) & 0x0f;
                        events.push(CycleEvent {
                            cycle,
                            action: Action::Write {
                                port: 0x88 + ch_idx as u8,
                                value: (vl << 4) | vr,
                            },
                        });
                    }
                }
                if ch.venv_timer != 0xff {
                    ch.venv_timer = ch.venv_timer.wrapping_sub(1);
                }
            }

            if ch.dur != 0 && frame_skip != 4 {
                ch.dur -= 1;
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

    let total_cycles = u64::from(simulated_ticks)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("compact PSG render cycle count overflow".into()))?;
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

    fn build_synthetic_compact_psg_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let base = 0x10000usize; // driver segment 0xF000

        // Init signature at base + 0x38
        rom[base + 0x38..base + 0x38 + 14].copy_from_slice(&INIT_PREFIX_A);
        rom[base + 0x38 + 14] = 0xb0;
        rom[base + 0x38 + 15] = 0x0f;
        rom[base + 0x38 + 16..base + 0x38 + 22].copy_from_slice(&INIT_SUFFIX_B);

        // In-segment song table lookup at base + 0x193 -> song_base = 0x09B2
        rom[base + 0x193..base + 0x193 + 7].copy_from_slice(&INSEG_SONG_SIG);
        rom[base + 0x193 + 7..base + 0x193 + 9].copy_from_slice(&0x09b2u16.to_le_bytes());

        // Pan table ref at base + 0x376 -> pan_off = 0x0936
        rom[base + 0x376..base + 0x379].copy_from_slice(&[0x2e, 0x8a, 0x86]);
        rom[base + 0x379..base + 0x37b].copy_from_slice(&0x0936u16.to_le_bytes());

        // Pitch table ref at base + 0x424 -> pitch_off = 0x0856
        rom[base + 0x424..base + 0x424 + 7].copy_from_slice(&PITCH_REF_SIG);
        rom[base + 0x424 + 7..base + 0x424 + 9].copy_from_slice(&0x0856u16.to_le_bytes());

        // Jump table dispatch at base + 0x48d -> jt_off = 0x049c (0x48d + 15)
        rom[base + 0x48d..base + 0x48d + 11].copy_from_slice(&JT_DISPATCH_SIG);
        rom[base + 0x48d + 11..base + 0x48d + 13].copy_from_slice(&0x049cu16.to_le_bytes());
        rom[base + 0x48d + 13] = 0xff;
        rom[base + 0x48d + 14] = 0xe5;

        // Vol env ref at base + 0x4ff -> venv_off = 0x0940
        rom[base + 0x4ff..base + 0x502].copy_from_slice(&[0x2e, 0x8b, 0xae]);
        rom[base + 0x502..base + 0x504].copy_from_slice(&0x0940u16.to_le_bytes());
        rom[base + 0x504..base + 0x507].copy_from_slice(&[0x89, 0x6c, 0x14]);

        // Pitch env ref at base + 0x51b -> penv_off = 0x0984
        rom[base + 0x51b..base + 0x51e].copy_from_slice(&[0x2e, 0x8b, 0xae]);
        rom[base + 0x51e..base + 0x520].copy_from_slice(&0x0984u16.to_le_bytes());
        rom[base + 0x520..base + 0x523].copy_from_slice(&[0x89, 0x6c, 0x1a]);

        // Wave ref at base + 0x5c6 -> wave_off = 0x098c
        rom[base + 0x5c6..base + 0x5c9].copy_from_slice(&[0x2e, 0x8b, 0xb4]);
        rom[base + 0x5c9..base + 0x5cb].copy_from_slice(&0x098cu16.to_le_bytes());
        rom[base + 0x5cb..base + 0x5cb + 7].copy_from_slice(&WAVE_COPY_SIG);

        // Pitch table: octave 0..3, note 1..12 = 0x0500..0x0700
        for oct in 0..4usize {
            for n in 1..13usize {
                let period = (0x0480 + oct * 0x80 + n * 0x10) as u16;
                let off = base + 0x0856 + (oct * 16 + n) * 2;
                rom[off..off + 2].copy_from_slice(&period.to_le_bytes());
            }
        }
        // Pan table
        rom[base + 0x0936..base + 0x0940]
            .copy_from_slice(&[0x80, 0x00, 0x59, 0x26, 0x40, 0x40, 0x26, 0x59, 0x00, 0x80]);
        // Vol env 0 -> 0x09a2: [0xEE, 0xFF]
        rom[base + 0x0940..base + 0x0942].copy_from_slice(&0x09a2u16.to_le_bytes());
        rom[base + 0x09a2..base + 0x09a4].copy_from_slice(&[0xee, 0xff]);
        // Pitch env 0 -> 0x09a4: [0x00, 0xFF]
        rom[base + 0x0984..base + 0x0986].copy_from_slice(&0x09a4u16.to_le_bytes());
        rom[base + 0x09a4..base + 0x09a6].copy_from_slice(&[0x00, 0xff]);
        // Wave 0 -> 0x0990: square wave
        rom[base + 0x098c..base + 0x098e].copy_from_slice(&0x0990u16.to_le_bytes());
        rom[base + 0x0990..base + 0x0998].fill(0x00);
        rom[base + 0x0998..base + 0x09a0].fill(0xff);

        // In-segment song table at 0x09B2: 1 song at rel +0x0002 -> 0x09B4
        rom[base + 0x09b2..base + 0x09b4].copy_from_slice(&0x0002u16.to_le_bytes());
        // Channel 0 active (prio=1), stream at rel +0x000e (0x09c0); ch1..3 inactive
        rom[base + 0x09b4] = 1;
        rom[base + 0x09b5..base + 0x09b7].copy_from_slice(&0x000eu16.to_le_bytes());
        // Stream at 0x09c0: set oct 2 (0x93), wave 0 (0xEA 0), venv 0 (0xFC 0), pan 0 (0xF4 0),
        // default dur 12 (0xFD 12), notes 1, 5, 8, end (0xFF)
        let seq = [
            0x93, 0xea, 0x00, 0xfc, 0x00, 0xf4, 0x00, 0xfd, 0x0c, 0x01, 0x05, 0x08, 0xff,
        ];
        rom[base + 0x09c0..base + 0x09c0 + seq.len()].copy_from_slice(&seq);

        rom
    }

    #[test]
    fn rejects_empty_and_zeroed_roms() {
        assert!(discover_compact_psg(&[]).is_err());
        assert!(discover_compact_psg(&vec![0u8; 0x2000]).is_err());
    }

    #[test]
    fn discovers_and_renders_synthetic_compact_psg_track() {
        let rom = build_synthetic_compact_psg_rom();
        let disc = discover_compact_psg(&rom).expect("discover compact psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_compact_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
