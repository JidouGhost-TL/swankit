//! Banked far-pointer VLQ 4-channel PSG + direct Sound DMA PCM driver
//! (`ws.sound.pcm-dma-psg`).
//!
//! Architecture:
//! - Song launcher indexes a 4-byte far-pointer table `(hdr_off: u16, hdr_seg: u16)`.
//! - Each song header starts with `ch_mask: u8`:
//!   - `ch_mask == 0`: direct Channel-2 Sound DMA PCM sample `(0x00, bank, rate_flags, off, seg, len)`.
//!   - `ch_mask != 0`: 5-byte sequence header `(ch_mask, prio, bank, seq_seg)`
//!     followed by one `u16` stream offset per set bit in `ch_mask`.
//! - Sequence streams use 7-bit big-endian VLQ durations scaled by per-channel
//!   timebase (`0x87`), far-pointer 16-byte wavetables (`0x82`), ADSR volume
//!   envelopes (`0x8E`), vibrato (`0x8C`), Ch3 sweep (`0x88`), Ch4 noise (`0x85`),
//!   far subroutines (`0x92`/`0x93`), loops (`0x95`/`0x96`), drum mode (`0x97`/`0x98`),
//!   and octave shift (`0x99`/`0x9A`).

use crate::drivers::common::{
    find_subslice, seg_off_to_rom, vblank_max_ticks, PsgEventSink, DEFAULT_SQUARE_WAVE,
};
use crate::hardware::{CPU_HZ, DMA_RATES};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Distinctive 14-byte prefix of the 108-word 11-bit period table.
const PITCH_TABLE_PREFIX: [u8; 14] = [
    0x44, 0x02, 0x97, 0x02, 0xe5, 0x02, 0x2e, 0x03, 0x73, 0x03, 0xb5, 0x03, 0xf2, 0x03,
];

/// Far-pointer song-table launcher tail:
/// `mov dl, dh; and dx, 0xff; shl dx, 2; add bx, dx; mov dx, [bx]; mov ds, [bx+2]`.
const LAUNCHER_TAIL: [u8; 16] = [
    0x8a, 0xd6, 0x81, 0xe2, 0xff, 0x00, 0xc1, 0xe2, 0x02, 0x03, 0xda, 0x8b, 0x17, 0x8e, 0x5f, 0x02,
];

/// Total 16-bit entries in the period table.
const PITCH_TABLE_LEN: usize = 108;
/// Index of note `0` within `pitch_table`.
const PITCH_BASE_INDEX: usize = 12;
/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_OPCODES_PER_TICK: usize = 256;
/// Maximum subroutine call nesting depth.
const MAX_CALL_STACK: usize = 4;
/// Silence tail in VBlank ticks appended after all channels finish.
const SILENCE_TAIL_TICKS: usize = 15;

/// Payload kind for a discovered track entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PcmDmaTrackKind {
    /// Multi-channel PSG sequence stream.
    Sequence {
        ch_mask: u8,
        bank: u8,
        seq_seg: u16,
        /// Active hardware channels `(hw_ch 0..3, stream_offset)`.
        channels: Vec<(u8, u16)>,
    },
    /// Direct Channel-2 Sound DMA PCM sample.
    DirectDma {
        bank: u8,
        flags: u8,
        seg: u16,
        off: u16,
        len: u16,
    },
}

/// One discovered BGM, SFX, or direct DMA PCM entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmDmaTrack {
    pub index: usize,
    pub is_bgm: bool,
    pub header_offset: usize,
    pub kind: PcmDmaTrackKind,
}

/// Complete discovery result for a banked far-pointer VLQ PSG+DMA ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmDmaPsgDiscovery {
    pub data_segment: u16,
    pub table_offset: u16,
    pub segment_file_offset: usize,
    pub pitch_table: [u16; PITCH_TABLE_LEN],
    pub tracks: Vec<PcmDmaTrack>,
}

impl PcmDmaPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let (chs, track_count, est) = match &t.kind {
                PcmDmaTrackKind::Sequence { channels, .. } => {
                    let mut c: Vec<u8> = channels.iter().map(|&(ch, _)| ch).collect();
                    c.sort_unstable();
                    c.dedup();
                    let n = c.len().max(1) as u16;
                    (c, n, if t.is_bgm { 30.0f32 } else { 3.0f32 })
                }
                PcmDmaTrackKind::DirectDma { .. } => (vec![1], 1, 2.0f32),
            };
            let (kind, name) = if t.is_bgm {
                bgm_num += 1;
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"))
            } else {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"))
            };
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: t.header_offset,
                first_track: t.index as u16,
                track_count,
                channels: chs,
                estimated_seconds: est,
                kind,
            });
        }
        out
    }
}

/// Resolve a `(bank, seg, off)` tuple to a ROM file offset, supporting linear
/// segments `>= 0x4000` as well as banked `0x2000` (ROM0) and `0x3000` (ROM1).
fn resolve_banked_rom(rom_len: usize, bank: u8, seg: u16, off: u16) -> Option<usize> {
    if seg >= 0x4000 {
        return seg_off_to_rom(rom_len, seg, off);
    }
    if seg == 0x2000 || seg == 0x3000 {
        let bank_count = rom_len / 0x10000;
        if bank_count == 0 {
            return None;
        }
        let bank_idx = usize::from(bank) % bank_count;
        let pos = bank_idx
            .checked_mul(0x10000)?
            .checked_add(usize::from(off))?;
        return (pos < rom_len).then_some(pos);
    }
    None
}

fn read_u8_banked(rom: &[u8], bank: u8, seg: u16, off: u16) -> Option<u8> {
    let pos = resolve_banked_rom(rom.len(), bank, seg, off)?;
    rom.get(pos).copied()
}

fn read_u16_banked(rom: &[u8], bank: u8, seg: u16, off: u16) -> Option<u16> {
    let lo = read_u8_banked(rom, bank, seg, off)?;
    let hi = read_u8_banked(rom, bank, seg, off.wrapping_add(1))?;
    Some(u16::from_le_bytes([lo, hi]))
}

fn read_vlq_banked(rom: &[u8], bank: u8, seg: u16, off: u16) -> Option<(u16, u16)> {
    let b0 = read_u8_banked(rom, bank, seg, off)?;
    if b0 & 0x80 == 0 {
        Some((u16::from(b0), 1))
    } else {
        let b1 = read_u8_banked(rom, bank, seg, off.wrapping_add(1))?;
        Some(((u16::from(b0 & 0x7f) << 7) | u16::from(b1), 2))
    }
}

/// Auto-detect a banked far-pointer VLQ PSG+DMA driver and enumerate its tracks.
pub fn discover_pcm_dma_psg(rom: &[u8]) -> Result<PcmDmaPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for banked VLQ PSG+DMA driver".into(),
        ));
    }

    // 1. Locate the 108-word pitch table across all signature hits.
    let mut pitch_scan = 0usize;
    let mut pitch_table_opt: Option<[u16; PITCH_TABLE_LEN]> = None;
    while pitch_scan + PITCH_TABLE_PREFIX.len() <= rom.len() {
        let Some(rel) = find_subslice(&rom[pitch_scan..], &PITCH_TABLE_PREFIX) else {
            break;
        };
        let pitch_off = pitch_scan + rel;
        if pitch_off + PITCH_TABLE_LEN * 2 <= rom.len() {
            let mut tbl = [0u16; PITCH_TABLE_LEN];
            for (i, slot) in tbl.iter_mut().enumerate() {
                let p = pitch_off + i * 2;
                *slot = u16::from_le_bytes([rom[p], rom[p + 1]]);
            }
            pitch_table_opt = Some(tbl);
            break;
        }
        pitch_scan = pitch_off + 1;
    }
    let pitch_table = pitch_table_opt
        .ok_or_else(|| Error::Malformed("banked VLQ PSG+DMA pitch table not found".into()))?;

    // 2. Locate the far-pointer song launcher across all signature hits.
    let mut scan = 13usize;
    while scan + LAUNCHER_TAIL.len() <= rom.len() {
        let Some(rel) = find_subslice(&rom[scan..], &LAUNCHER_TAIL) else {
            break;
        };
        let h = scan + rel;
        scan = h + 1;

        // Allow optional `push dx` (0x52) immediately preceding LAUNCHER_TAIL.
        let hdr_end = if h >= 1 && rom[h - 1] == 0x52 {
            h - 1
        } else {
            h
        };
        if hdr_end < 12 {
            continue;
        }
        let pre = &rom[hdr_end - 12..hdr_end];
        if pre[0] != 0x80
            || pre[1] != 0xfe
            || pre[3] != 0x73
            || pre[5] != 0x68
            || pre[8] != 0x1f
            || pre[9] != 0xbb
        {
            continue;
        }
        let count = usize::from(pre[2]);
        let table_seg = u16::from_le_bytes([pre[6], pre[7]]);
        let table_off = u16::from_le_bytes([pre[10], pre[11]]);
        if count == 0 || table_seg < 0x4000 {
            continue;
        }
        let Some(segment_file_offset) = seg_off_to_rom(rom.len(), table_seg, 0) else {
            continue;
        };

        let mut bgm_tracks = Vec::new();
        let mut sfx_tracks = Vec::new();
        let mut dma_tracks = Vec::new();

        for idx in 0..count {
            let entry_off = table_off.wrapping_add((idx * 4) as u16);
            let Some(hdr_off) = read_u16_banked(rom, 0, table_seg, entry_off) else {
                continue;
            };
            let Some(hdr_seg) = read_u16_banked(rom, 0, table_seg, entry_off.wrapping_add(2))
            else {
                continue;
            };
            let Some(hdr_rom) = seg_off_to_rom(rom.len(), hdr_seg, hdr_off) else {
                continue;
            };
            let Some(&ch_mask) = rom.get(hdr_rom) else {
                continue;
            };
            if ch_mask == 0 {
                // Direct Sound DMA PCM entry (9 bytes):
                // [0x00, bank, rate_flags, off:u16, seg:u16, len:u16].
                if hdr_rom + 9 > rom.len() {
                    continue;
                }
                let bank = rom[hdr_rom + 1];
                let flags = rom[hdr_rom + 2];
                let d_off = u16::from_le_bytes([rom[hdr_rom + 3], rom[hdr_rom + 4]]);
                let d_seg = u16::from_le_bytes([rom[hdr_rom + 5], rom[hdr_rom + 6]]);
                let d_len = u16::from_le_bytes([rom[hdr_rom + 7], rom[hdr_rom + 8]]);
                if d_len > 0 && resolve_banked_rom(rom.len(), bank, d_seg, d_off).is_some() {
                    dma_tracks.push(PcmDmaTrack {
                        index: idx,
                        is_bgm: false,
                        header_offset: hdr_rom,
                        kind: PcmDmaTrackKind::DirectDma {
                            bank,
                            flags,
                            seg: d_seg,
                            off: d_off,
                            len: d_len,
                        },
                    });
                }
                continue;
            }

            let nch = ch_mask.count_ones() as usize;
            if nch == 0 || nch > 8 || hdr_rom + 5 + nch * 2 > rom.len() {
                continue;
            }
            let bank = rom[hdr_rom + 2];
            let seq_seg = u16::from_le_bytes([rom[hdr_rom + 3], rom[hdr_rom + 4]]);

            let mut channels = Vec::with_capacity(nch);
            let mut ptr_idx = 0usize;
            let mut valid = true;
            for bit in 0..8u8 {
                if (ch_mask & (1 << bit)) != 0 {
                    let p = hdr_rom + 5 + ptr_idx * 2;
                    let s_off = u16::from_le_bytes([rom[p], rom[p + 1]]);
                    if resolve_banked_rom(rom.len(), bank, seq_seg, s_off).is_none() {
                        valid = false;
                        break;
                    }
                    channels.push((bit & 3, s_off));
                    ptr_idx += 1;
                }
            }
            if !valid || channels.is_empty() {
                continue;
            }
            // Filter immediate-stop stubs where every channel starts with 0xFF.
            if channels
                .iter()
                .all(|&(_, s_off)| read_u8_banked(rom, bank, seq_seg, s_off) == Some(0xff))
            {
                continue;
            }

            let is_bgm = (ch_mask & 0xf0) != 0;
            let track = PcmDmaTrack {
                index: idx,
                is_bgm,
                header_offset: hdr_rom,
                kind: PcmDmaTrackKind::Sequence {
                    ch_mask,
                    bank,
                    seq_seg,
                    channels,
                },
            };
            if is_bgm {
                bgm_tracks.push(track);
            } else {
                sfx_tracks.push(track);
            }
        }

        bgm_tracks.extend(sfx_tracks);
        bgm_tracks.extend(dma_tracks);
        if !bgm_tracks.is_empty() {
            return Ok(PcmDmaPsgDiscovery {
                data_segment: table_seg,
                table_offset: table_off,
                segment_file_offset,
                pitch_table,
                tracks: bgm_tracks,
            });
        }
    }

    Err(Error::Malformed(
        "banked VLQ PSG+DMA song launcher not found".into(),
    ))
}

struct ChannelState {
    active: bool,
    hw_ch: u8,
    bank: u8,
    seg: u16,
    pc: u16,
    loop_pc: u16,
    loop_count: u8,
    call_stack: [(u16, u16); MAX_CALL_STACK],
    call_depth: usize,
    timer: u16,
    off_time: u16,
    pitch: u16,
    flags: u16,
    note_off: bool,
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
}

impl ChannelState {
    fn new(hw_ch: u8, bank: u8, seg: u16, pc: u16) -> Self {
        Self {
            active: true,
            hw_ch,
            bank,
            seg,
            pc,
            loop_pc: pc,
            loop_count: 0,
            call_stack: [(0, 0); MAX_CALL_STACK],
            call_depth: 0,
            timer: 1,
            off_time: 0,
            pitch: 0,
            flags: 0,
            note_off: false,
            wave_seg: 0,
            wave_off: 0,
            wave_loaded: (0, 0),
            volume: 0x0f,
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
            env_vol: 0xff,
            env_timer: 0,
        }
    }
}

/// Step the `(duration, stereo_vol)` envelope table (`0xFE` = sustain, `0xFF` = hold).
fn step_envelope(rom: &[u8], ch: &mut ChannelState) {
    if ch.env_seg < 0x4000 {
        return;
    }
    if ch.env_timer > 0 {
        ch.env_timer -= 1;
        return;
    }
    for _ in 0..8 {
        let p = ch.env_off.wrapping_add(u16::from(ch.env_idx));
        let dur = read_u8_banked(rom, 0, ch.env_seg, p).unwrap_or(0xff);
        if dur == 0xff {
            ch.env_timer = 0xff;
            return;
        }
        if dur == 0xfe {
            if !ch.note_off {
                return;
            }
            ch.env_idx = ch.env_idx.wrapping_add(1);
            continue;
        }
        ch.env_timer = i16::from(dur);
        ch.env_vol = read_u8_banked(rom, 0, ch.env_seg, p.wrapping_add(1)).unwrap_or(0);
        ch.env_idx = ch.env_idx.wrapping_add(2);
        return;
    }
}

fn fetch_next(
    rom: &[u8],
    pitch_table: &[u16; PITCH_TABLE_LEN],
    ch: &mut ChannelState,
    cycle: u64,
    sink: &mut PsgEventSink,
) {
    let mut cmds = 0usize;
    while cmds < MAX_OPCODES_PER_TICK && ch.active {
        cmds += 1;
        let Some(op) = read_u8_banked(rom, ch.bank, ch.seg, ch.pc) else {
            ch.active = false;
            return;
        };

        if op < 0x80 {
            ch.pc = ch.pc.wrapping_add(1);
            // In Ch4 noise mode (`flags & 0x0080 != 0`), notes carry a raw 2-byte
            // big-endian 11-bit period `(op, lo)` before the VLQ gate/off durations.
            let raw_pitch_lo = if (ch.flags & 0x0080) != 0 {
                let Some(lo) = read_u8_banked(rom, ch.bank, ch.seg, ch.pc) else {
                    ch.active = false;
                    return;
                };
                ch.pc = ch.pc.wrapping_add(1);
                Some(lo)
            } else {
                None
            };
            let Some((v1, n1)) = read_vlq_banked(rom, ch.bank, ch.seg, ch.pc) else {
                ch.active = false;
                return;
            };
            ch.pc = ch.pc.wrapping_add(n1);
            let tb = u16::from(ch.timebase.max(1));
            let gate = v1.wrapping_mul(tb);

            // In drum mode (`flags & 0x210 != 0`), notes carry only one VLQ duration.
            if (ch.flags & 0x210) != 0 {
                ch.timer = gate.max(1);
                ch.off_time = 0;
                return;
            }

            let Some((v2, n2)) = read_vlq_banked(rom, ch.bank, ch.seg, ch.pc) else {
                ch.active = false;
                return;
            };
            ch.pc = ch.pc.wrapping_add(n2);
            let off = v2.wrapping_mul(tb);

            if gate == 0 {
                ch.note_off = true;
                ch.timer = off.max(1);
                ch.off_time = 0;
                return;
            }
            if let Some(lo) = raw_pitch_lo {
                ch.pitch = ((u16::from(op) << 8) | u16::from(lo)) & 0x07ff;
            } else {
                let mut note_signed = i32::from(op) + i32::from(ch.transpose);
                if (ch.flags & 0x100) != 0 {
                    note_signed -= 12;
                }
                let idx = (PITCH_BASE_INDEX as i32 + note_signed)
                    .clamp(0, (PITCH_TABLE_LEN - 1) as i32) as usize;
                let base_pitch = pitch_table[idx];
                ch.pitch = base_pitch.wrapping_add(ch.detune as i16 as u16);
            }

            ch.note_off = false;
            ch.flags |= 0x2000;
            ch.timer = gate.max(1);
            ch.off_time = off;

            ch.vib_idx = 0;
            ch.vib_timer = ch.vib_delay;
            ch.env_timer = 0;
            ch.env_idx = 0;
            if ch.env_seg >= 0x4000 {
                let st = read_u8_banked(rom, 0, ch.env_seg, ch.env_off).unwrap_or(0);
                ch.flags = (ch.flags & 0xffe0) | u16::from(st & 0x1f);
            }
            return;
        }

        match op {
            0xff | 0x8a | 0x90 | 0x91 | 0x9b => {
                ch.active = false;
                sink.write_port(cycle, 0x88 + ch.hw_ch, 0);
                return;
            }
            0x80 => {
                ch.volume =
                    read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0xf0);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x81 => {
                ch.transpose =
                    read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0) as i8;
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x82 => {
                ch.wave_seg =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                ch.wave_off =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
            }
            0x83 => {
                ch.detune =
                    read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0) as i8;
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x84 => {
                ch.pan =
                    read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0xff);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x85 => {
                if ch.hw_ch == 3 {
                    let val =
                        read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                    ch.flags |= 0x08c0;
                    sink.write_port(cycle, 0x8e, (val & 7) | 0x18);
                }
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x86 => {
                if ch.hw_ch == 3 {
                    ch.flags &= 0xe33f;
                }
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x87 => {
                ch.timebase =
                    read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(1);
                ch.pc = ch.pc.wrapping_add(2);
            }
            0x88 => {
                if ch.hw_ch == 2 {
                    let step =
                        read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                    let time =
                        read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(2)).unwrap_or(0);
                    ch.flags |= 0x1040;
                    sink.write_port(cycle, 0x8c, step);
                    sink.write_port(cycle, 0x8d, time);
                }
                ch.pc = ch.pc.wrapping_add(3);
            }
            0x89 => {
                if ch.hw_ch == 2 {
                    ch.flags &= 0xe3bf;
                }
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8b => {
                ch.flags |= 0x200;
                ch.flags &= !0x10;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8f => {
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x8c => {
                let vseg =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let voff =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
                if vseg >= 0x4000 {
                    if let Some((delay, n)) = read_vlq_banked(rom, 0, vseg, voff) {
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
                let eseg =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let eoff =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.pc = ch.pc.wrapping_add(5);
                ch.env_seg = eseg;
                ch.env_off = eoff;
                ch.env_timer = 0;
                ch.env_idx = 0;
                if eseg >= 0x4000 {
                    let st = read_u8_banked(rom, 0, eseg, eoff).unwrap_or(0);
                    ch.flags = (ch.flags & 0xffe0) | u16::from(st & 0x1f);
                }
            }
            0x92 => {
                let tseg =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let toff =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                if ch.call_depth < MAX_CALL_STACK {
                    ch.call_stack[ch.call_depth] = (ch.seg, ch.pc.wrapping_add(5));
                    ch.call_depth += 1;
                }
                ch.seg = tseg;
                ch.pc = toff;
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
                let tseg =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                let toff =
                    read_u16_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(3)).unwrap_or(0);
                ch.seg = tseg;
                ch.pc = toff;
            }
            0x95 => {
                ch.pc = ch.pc.wrapping_add(1);
                ch.loop_pc = ch.pc;
                ch.loop_count = 0;
            }
            0x96 => {
                let cnt = read_u8_banked(rom, ch.bank, ch.seg, ch.pc.wrapping_add(1)).unwrap_or(0);
                if cnt == 0 {
                    ch.pc = ch.loop_pc;
                } else if ch.loop_count == 0 {
                    if cnt <= 1 {
                        ch.pc = ch.pc.wrapping_add(2);
                    } else {
                        ch.loop_count = cnt - 1;
                        ch.pc = ch.loop_pc;
                    }
                } else {
                    ch.loop_count -= 1;
                    if ch.loop_count == 0 {
                        ch.pc = ch.pc.wrapping_add(2);
                    } else {
                        ch.pc = ch.loop_pc;
                    }
                }
            }
            0x97 => {
                ch.flags |= 0x10;
                ch.flags &= !0x200;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x98 => {
                ch.flags &= !0x210;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x99 => {
                ch.flags |= 0x100;
                ch.pc = ch.pc.wrapping_add(1);
            }
            0x9a => {
                ch.flags &= !0x100;
                ch.pc = ch.pc.wrapping_add(1);
            }
            _ => {
                ch.pc = ch.pc.wrapping_add(1);
            }
        }
    }
    ch.timer = 1;
}

/// Synthesize one discovered track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_pcm_dma_psg_track_wav(
    rom: &[u8],
    disc: &PcmDmaPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let max_cycles = (max_ticks as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x8f, 0x01);
    sink.write_port(0, 0x90, 0x00);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
    }
    sink.push_waves(0);

    match &track.kind {
        PcmDmaTrackKind::DirectDma {
            bank,
            flags,
            seg,
            off,
            len,
        } => {
            let rate_idx = usize::from(2u8.saturating_sub(flags & 1));
            let rate_hz = DMA_RATES[rate_idx.min(3)];
            let step = u64::from(CPU_HZ / rate_hz);
            sink.write_port(0, 0x94, 0x0f);
            sink.write_port(0, 0x90, 0x22);
            let mut cycle = 0u64;
            if let Some(base) = resolve_banked_rom(rom.len(), *bank, *seg, *off) {
                for i in 0..usize::from(*len) {
                    if cycle >= max_cycles || sink.is_full() {
                        break;
                    }
                    let Some(&sample) = rom.get(base.saturating_add(i)) else {
                        break;
                    };
                    sink.write_port(cycle, 0x89, sample);
                    cycle = cycle.saturating_add(step);
                }
            }
            let end_cycle = cycle.saturating_add(DEFAULT_CYCLES_PER_TICK * 4);
            sink.write_port(cycle, 0x89, 0);
            sink.write_port(cycle, 0x94, 0);
            sink.write_port(cycle, 0x90, 0);
            sink.finish_wav(end_cycle.max(DEFAULT_CYCLES_PER_TICK))
        }
        PcmDmaTrackKind::Sequence {
            bank,
            seq_seg,
            channels: ch_defs,
            ..
        } => {
            let mut channels: Vec<ChannelState> = ch_defs
                .iter()
                .map(|&(hw_ch, off)| ChannelState::new(hw_ch, *bank, *seq_seg, off))
                .collect();

            let mut last_ctrl = 0u8;
            let mut simulated_ticks = 0usize;
            let mut idle_ticks = 0usize;

            for tick in 0..max_ticks {
                if sink.is_full() {
                    break;
                }
                let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
                let mut next_ctrl = 0u8;

                for ch in &mut channels {
                    if !ch.active {
                        continue;
                    }
                    if ch.timer > 0 {
                        ch.timer -= 1;
                    }
                    if ch.timer == 0 {
                        if ch.off_time > 0 {
                            ch.note_off = true;
                            ch.timer = ch.off_time;
                            ch.off_time = 0;
                        } else {
                            fetch_next(rom, &disc.pitch_table, ch, cycle, &mut sink);
                            if !ch.active {
                                continue;
                            }
                        }
                    }

                    if (ch.flags & 0x210) != 0 {
                        continue;
                    }

                    // Vibrato update.
                    if ch.vib_timer > 0 {
                        ch.vib_timer -= 1;
                        if ch.vib_timer == 0 && ch.vib_seg >= 0x4000 {
                            let mut p = ch.vib_off.wrapping_add(u16::from(ch.vib_idx));
                            let mut d = read_u8_banked(rom, 0, ch.vib_seg, p).unwrap_or(0xff);
                            if d == 0xff {
                                ch.vib_idx = 0;
                                p = ch.vib_off;
                                d = read_u8_banked(rom, 0, ch.vib_seg, p).unwrap_or(0);
                            }
                            ch.vib_timer = u16::from(d);
                            let delta = read_u8_banked(rom, 0, ch.vib_seg, p.wrapping_add(1))
                                .unwrap_or(0) as i8;
                            ch.vib_idx = ch.vib_idx.wrapping_add(2);
                            ch.pitch = ch.pitch.wrapping_add(delta as i16 as u16);
                        }
                    }

                    step_envelope(rom, ch);

                    if ch.wave_seg >= 0x4000 && (ch.wave_seg, ch.wave_off) != ch.wave_loaded {
                        if let Some(pos) = seg_off_to_rom(rom.len(), ch.wave_seg, ch.wave_off) {
                            if let Some(wave) = rom
                                .get(pos..pos + 16)
                                .and_then(|s| <[u8; 16]>::try_from(s).ok())
                            {
                                sink.load_wave(cycle, ch.hw_ch, &wave);
                            }
                        }
                        ch.wave_loaded = (ch.wave_seg, ch.wave_off);
                    }

                    let sweep_on = (ch.flags & 0x1000) != 0;
                    let write_pitch_now = if sweep_on {
                        if (ch.flags & 0x2000) != 0 {
                            ch.flags &= !0x2000;
                            !ch.note_off
                        } else {
                            false
                        }
                    } else {
                        !ch.note_off
                    };
                    if write_pitch_now {
                        sink.write_pitch(cycle, ch.hw_ch, ch.pitch);
                    }

                    let vol_byte = if ch.note_off && ch.env_seg < 0x4000 {
                        0
                    } else {
                        let scale = u16::from(ch.volume & 0x0f);
                        let raw_l = u16::from(ch.env_vol >> 4);
                        let raw_r = u16::from(ch.env_vol & 0x0f);
                        let l = if raw_l == 0 || scale == 0 {
                            0
                        } else {
                            ((raw_l * scale + 15) >> 4).min(15) as u8
                        };
                        let r = if raw_r == 0 || scale == 0 {
                            0
                        } else {
                            ((raw_r * scale + 15) >> 4).min(15) as u8
                        };
                        let out_l = l.min(ch.pan >> 4);
                        let out_r = r.min(ch.pan & 0x0f);
                        (out_l << 4) | out_r
                    };
                    sink.write_port(cycle, 0x88 + ch.hw_ch, vol_byte);

                    next_ctrl |= 1u8 << ch.hw_ch;
                    if (ch.flags & 0x40) != 0 {
                        next_ctrl |= 0x10u8 << ch.hw_ch;
                    }
                }

                if next_ctrl != last_ctrl {
                    last_ctrl = next_ctrl;
                    sink.write_port(cycle, 0x90, next_ctrl);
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

            let total_cycles = (simulated_ticks as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
            let _ = DEFAULT_SQUARE_WAVE;
            sink.finish_wav(total_cycles)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let seg: u16 = 0xf000;
        let seg_off = seg_off_to_rom(rom.len(), seg, 0).unwrap();

        // 108-word pitch table at seg_off + 0x0018.
        let pitch_pos = seg_off + 0x18;
        rom[pitch_pos..pitch_pos + PITCH_TABLE_PREFIX.len()].copy_from_slice(&PITCH_TABLE_PREFIX);
        for i in 7..PITCH_TABLE_LEN {
            let p = (0x0420u16 + (i as u16) * 3).min(0x07f0);
            rom[pitch_pos + i * 2..pitch_pos + i * 2 + 2].copy_from_slice(&p.to_le_bytes());
        }

        // Song launcher in code area (0x1000).
        let tbl_off: u16 = 0x0200;
        let l = 0x1000usize;
        rom[l..l + 12].copy_from_slice(&[
            0x80,
            0xfe,
            0x03,
            0x73,
            0x1e,
            0x68,
            seg as u8,
            (seg >> 8) as u8,
            0x1f,
            0xbb,
            tbl_off as u8,
            (tbl_off >> 8) as u8,
        ]);
        rom[l + 12..l + 12 + LAUNCHER_TAIL.len()].copy_from_slice(&LAUNCHER_TAIL);

        // Song table: entry 0 = PSG BGM at 0x0220, entry 1 = Direct DMA at 0x0240,
        // entry 2 = Ch4 noise SFX with raw 11-bit period at 0x0280.
        rom[seg_off + 0x200..seg_off + 0x204].copy_from_slice(&[
            0x20,
            0x02,
            seg as u8,
            (seg >> 8) as u8,
        ]);
        rom[seg_off + 0x204..seg_off + 0x208].copy_from_slice(&[
            0x40,
            0x02,
            seg as u8,
            (seg >> 8) as u8,
        ]);
        rom[seg_off + 0x208..seg_off + 0x20c].copy_from_slice(&[
            0x80,
            0x02,
            seg as u8,
            (seg >> 8) as u8,
        ]);

        // Entry 0 header: ch_mask=0x10 (BGM ch0), prio=8, bank=0, seq_seg=0xF000, ch0=0x0260.
        rom[seg_off + 0x220..seg_off + 0x227].copy_from_slice(&[
            0x10,
            0x08,
            0x00,
            seg as u8,
            (seg >> 8) as u8,
            0x60,
            0x02,
        ]);
        // Stream at 0x0260: vol=0x0F, timebase=4, notes, stop.
        let stream: [u8; 16] = [
            0x80, 0x0f, 0x87, 0x04, 0x18, 0x06, 0x02, 0x1c, 0x06, 0x02, 0x1f, 0x08, 0x02, 0xff,
            0x00, 0x00,
        ];
        rom[seg_off + 0x260..seg_off + 0x260 + stream.len()].copy_from_slice(&stream);

        // Entry 1 header (9 bytes): direct DMA PCM in bank 0, seg 0x3000, off=0x0300, len=512.
        rom[seg_off + 0x240..seg_off + 0x249].copy_from_slice(&[
            0x00, // ch_mask == 0 (DirectDma)
            0x00, // bank 0
            0x00, // rate_flags = 0 (12 kHz)
            0x00, 0x03, // d_off = 0x0300
            0x00, 0x30, // d_seg = 0x3000 (banked ROM1)
            0x00, 0x02, // d_len = 512
        ]);
        for i in 0..512usize {
            rom[0x0300 + i] = if (i / 8) % 2 == 0 { 0xe0 } else { 0x20 };
        }

        // Entry 2 header: ch_mask=0x08 (SFX ch4 noise), prio=4, bank=0, seq_seg=0xF000, ch3=0x0290.
        rom[seg_off + 0x280..seg_off + 0x287].copy_from_slice(&[
            0x08,
            0x04,
            0x00,
            seg as u8,
            (seg >> 8) as u8,
            0x90,
            0x02,
        ]);
        // Ch4 noise stream: timebase=1, noise mode 0 (`0x85 0x00`), vol=0x0f,
        // raw 11-bit pitch `0x07 0xc0`, gate=4, off=0, stop (`0xff`).
        let noise_stream: [u8; 11] = [
            0x87, 0x01, 0x85, 0x00, 0x80, 0x0f, 0x07, 0xc0, 0x04, 0x00, 0xff,
        ];
        rom[seg_off + 0x290..seg_off + 0x290 + noise_stream.len()].copy_from_slice(&noise_stream);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_pcm_dma_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_pcm_dma_psg(&rom).expect("discover synthetic pcm-dma-psg");
        assert_eq!(disc.tracks.len(), 3);
        assert!(disc.tracks[0].is_bgm);
        assert!(!disc.tracks[1].is_bgm);
        assert!(!disc.tracks[2].is_bgm);

        for idx in 0..3 {
            let wav = render_pcm_dma_psg_track_wav(&rom, &disc, idx, 2.0).expect("render wav");
            assert!(wav.len() > 44);
            let (samples, _) = wav[44..].as_chunks::<2>();
            let peak = samples
                .iter()
                .map(|&b| i16::from_le_bytes(b).unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(peak > 100, "track {idx} expected audible WAV, peak={peak}");
            if idx == 1 {
                // Ch4 noise SFX with `0x07 0xc0 0x04 0x00 0xff` should finish quickly (< 0.5s),
                // not hang on `0xc0 0x04` as a 2-byte VLQ.
                let frames = samples.len() / 2;
                assert!(
                    frames < 12_000,
                    "Ch4 noise SFX should finish quickly, got {frames} frames"
                );
            }
        }
    }
}
