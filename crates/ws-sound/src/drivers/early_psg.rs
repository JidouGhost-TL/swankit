//! Interleaved channel-mask 4-channel PSG+voice sound driver.
//!
//! Architecture:
//! - Single interleaved bytecode stream per song/SFX driving up to 4 WonderSwan
//!   PSG channels simultaneously (`mask = op & 0xF0`, bits 7..4 = HW ch 0..3),
//!   ticked at VBlank (75 Hz, 40,704 CPU cycles).
//! - Data segment (`data_seg:0x0000`) begins with a 4-word header of offsets
//!   `[wave_tbl, voice_tbl, env_tbl, vib_tbl]`, followed immediately at `+0x08`
//!   by a 3-byte-record song/SFX table `(slot_prio: u8, seq_off: u16)`.
//! - Control opcodes (`lo == 0` or `lo == 0xD`) handle duration, tempo, jumps,
//!   1-deep subroutines, 2 nested loop counters, channel masks, and Ch2 voice /
//!   Ch4 noise flags; parameter opcodes (`lo == 1..=0xC`) write per-channel
//!   attributes for every bit set in `op & 0xF0`; note step (`lo == 0xE`) reads
//!   one note byte per masked channel and advances `dur * tempo` VBlank ticks.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
    DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Hardware-init signature: `mov al, 0x2f; out 0x90, al; mov al, 0x0b; out 0x91, al`.
const INIT_SIG: [u8; 8] = [0xb0, 0x2f, 0xe6, 0x90, 0xb0, 0x0b, 0xe6, 0x91];

/// Wave-copy suffix right after `mov ax, <data_seg>`:
/// `mov ds, ax; mov si, [0]; mov cx, 0x20` (followed by optional `cld`, then `rep movsw; mov al, 0x0a; out 0x8f, al`).
const WAVE_COPY_PREFIX: [u8; 9] = [0x8e, 0xd8, 0x8b, 0x36, 0x00, 0x00, 0xb9, 0x20, 0x00];
const WAVE_COPY_TAIL: [u8; 6] = [0xf3, 0xa5, 0xb0, 0x0a, 0xe6, 0x8f];

/// Pitch-table lookup prefix: `mov dx, cs:[bp + imm16]`.
const PITCH_REF_PRE: [u8; 3] = [0x2e, 0x8b, 0x96];

/// Attenuation-to-volume LUT prefix: `mov cl, cs:[bp + imm16]`.
const ATTEN_REF_PRE: [u8; 3] = [0x2e, 0x8a, 0x8e];

const MAX_COMMANDS_PER_TICK: usize = 256;
const MAX_SONGS: usize = 256;
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX track in an interleaved channel-mask PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyPsgTrack {
    pub index: usize,
    pub slot: u8,
    pub is_sfx: bool,
    pub seq_off: u16,
    pub file_offset: usize,
}

/// Complete discovery result for an interleaved channel-mask PSG ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyPsgDiscovery {
    pub drv_base: usize,
    pub data_seg: u16,
    pub data_file_offset: usize,
    pub pitch_tbl_off: u16,
    pub atten_tbl_off: u16,
    pub wave_tbl_off: u16,
    pub voice_tbl_off: u16,
    pub env_tbl_off: u16,
    pub vib_tbl_off: u16,
    pub tracks: Vec<EarlyPsgTrack>,
}

impl EarlyPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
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
                offset: t.file_offset,
                first_track: t.index as u16,
                track_count: 4,
                channels: vec![0, 1, 2, 3],
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

/// Quick static check that a track reaches at least one note-step opcode (`lo == 0xE`)
/// before terminating (`0x70`) without hitting out-of-bounds.
fn has_playable_note_step(rom: &[u8], data_off: usize, start_off: u16) -> bool {
    let mut pos = start_off;
    for _ in 0..48 {
        let Some(&op) = rom.get(data_off.saturating_add(usize::from(pos))) else {
            return false;
        };
        pos = pos.wrapping_add(1);
        let lo = op & 0x0f;
        let mask_bits = (op & 0xf0).count_ones() as u16;
        match lo {
            0x00 | 0x0d => match op & 0xf0 {
                0x00 | 0x10 | 0x60 | 0x80 | 0x90 | 0xc0..=0xf0 => {
                    pos = pos.wrapping_add(1);
                }
                0x20 | 0x30 => {
                    let Some(target) = read_u16_le(rom, data_off.saturating_add(usize::from(pos)))
                    else {
                        return false;
                    };
                    pos = target;
                }
                0x40 | 0x50 | 0xa0 | 0xb0 => {
                    pos = pos.wrapping_add(3);
                }
                0x70 => return false,
                _ => {}
            },
            0x01 => pos = pos.wrapping_add(1),
            0x02..=0x0c => pos = pos.wrapping_add(mask_bits),
            0x0e => return mask_bits > 0,
            _ => return false,
        }
    }
    false
}

/// Attempt to discover an interleaved channel-mask PSG driver in `rom`.
pub fn discover_early_psg(rom: &[u8]) -> Result<EarlyPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for early PSG driver".into(),
        ));
    }
    let mut search_pos = 0usize;
    while search_pos + INIT_SIG.len() + 32 <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_pos..], &INIT_SIG) else {
            break;
        };
        let init_hit = search_pos + rel;
        search_pos = init_hit + 1;

        let drv_base = init_hit & !0xffff;
        let Some(seg) = rom.get(drv_base..drv_base.saturating_add(0x10000).min(rom.len())) else {
            continue;
        };
        let init_rel = init_hit - drv_base;

        // Locate `B8 <data_seg> + WAVE_COPY_PREFIX + [0xFC]? + WAVE_COPY_TAIL` within 24 bytes after INIT_SIG.
        let win_end = init_rel.saturating_add(INIT_SIG.len() + 44).min(seg.len());
        let mut data_seg = None;
        for p in init_rel + INIT_SIG.len()
            ..win_end.saturating_sub(3 + WAVE_COPY_PREFIX.len() + WAVE_COPY_TAIL.len())
        {
            if seg[p] == 0xb8 && seg[p + 3..p + 3 + WAVE_COPY_PREFIX.len()] == WAVE_COPY_PREFIX {
                let after = p + 3 + WAVE_COPY_PREFIX.len();
                let tail_off = if seg.get(after) == Some(&0xfc) {
                    after + 1
                } else {
                    after
                };
                if seg.get(tail_off..tail_off + WAVE_COPY_TAIL.len()) == Some(&WAVE_COPY_TAIL) {
                    data_seg = read_u16_le(seg, p + 1);
                    break;
                }
            }
        }
        let Some(data_seg) = data_seg else {
            continue;
        };
        let Some(data_file_offset) = linear_seg_to_file_offset(rom.len(), data_seg) else {
            continue;
        };

        // Locate pitch_tbl_off and atten_tbl_off in driver code after init_rel.
        let code_tail = &seg[init_rel..init_rel.saturating_add(0xc00).min(seg.len())];
        let Some(pt_rel) = find_subslice(code_tail, &PITCH_REF_PRE) else {
            continue;
        };
        let Some(pitch_tbl_off) = read_u16_le(code_tail, pt_rel + PITCH_REF_PRE.len()) else {
            continue;
        };
        let Some(at_rel) = find_subslice(&code_tail[pt_rel..], &ATTEN_REF_PRE) else {
            continue;
        };
        let Some(atten_tbl_off) = read_u16_le(code_tail, pt_rel + at_rel + ATTEN_REF_PRE.len())
        else {
            continue;
        };

        // Read 4-word data segment header.
        let (Some(wave_tbl_off), Some(voice_tbl_off), Some(env_tbl_off), Some(vib_tbl_off)) = (
            read_u16_le(rom, data_file_offset),
            read_u16_le(rom, data_file_offset.saturating_add(2)),
            read_u16_le(rom, data_file_offset.saturating_add(4)),
            read_u16_le(rom, data_file_offset.saturating_add(6)),
        ) else {
            continue;
        };
        let min_hdr = [wave_tbl_off, voice_tbl_off, env_tbl_off, vib_tbl_off]
            .into_iter()
            .filter(|&x| x > 8)
            .min()
            .unwrap_or(8);
        if min_hdr <= 11 {
            continue;
        }
        let max_entries = (usize::from(min_hdr - 8) / 3).min(MAX_SONGS);

        let mut tracks = Vec::new();
        let mut seen_offs = Vec::new();
        for idx in 0..max_entries {
            let ep = data_file_offset.saturating_add(8 + idx * 3);
            let Some(&slot_prio) = rom.get(ep) else {
                break;
            };
            let Some(seq_off) = read_u16_le(rom, ep + 1) else {
                break;
            };
            let slot = slot_prio & 0x0f;
            if slot >= 4 || seq_off < 8 {
                break;
            }
            let file_offset = data_file_offset.saturating_add(usize::from(seq_off));
            if file_offset >= rom.len() || seen_offs.contains(&seq_off) {
                continue;
            }
            if !has_playable_note_step(rom, data_file_offset, seq_off) {
                continue;
            }
            seen_offs.push(seq_off);
            let is_sfx = slot != 3 && (slot_prio & 0x80) != 0;
            tracks.push(EarlyPsgTrack {
                index: idx,
                slot,
                is_sfx,
                seq_off,
                file_offset,
            });
        }

        if !tracks.is_empty() {
            return Ok(EarlyPsgDiscovery {
                drv_base,
                data_seg,
                data_file_offset,
                pitch_tbl_off,
                atten_tbl_off,
                wave_tbl_off,
                voice_tbl_off,
                env_tbl_off,
                vib_tbl_off,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no interleaved channel-mask PSG driver found".into(),
    ))
}

#[derive(Clone, Copy)]
struct ChParam {
    atten: u8,
    pan: u8,
    note_done: u8,
    transpose: i8,
    detune: u8,
    env_idx: u8,
    vib_idx: u8,
    gate_len: u8,
    gate_cnt: u8,
    tie_cnt: u8,
    note: u8,
    wave_or_noise: u8,
    env_pos: u8,
    env_acc: u8,
    vib_pos: u8,
    env_level: u8,
}

impl ChParam {
    fn new() -> Self {
        Self {
            atten: 0,
            pan: 0,
            note_done: 0,
            transpose: 0,
            detune: 0,
            env_idx: 0,
            vib_idx: 0,
            gate_len: 0,
            gate_cnt: 0,
            tie_cnt: 0,
            note: 0,
            wave_or_noise: 0,
            env_pos: 0,
            env_acc: 0,
            vib_pos: 0,
            env_level: 0xff,
        }
    }
}

fn read_data_u8(rom: &[u8], disc: &EarlyPsgDiscovery, off: u16) -> Option<u8> {
    rom.get(disc.data_file_offset.saturating_add(usize::from(off)))
        .copied()
}

fn read_data_u16(rom: &[u8], disc: &EarlyPsgDiscovery, off: u16) -> Option<u16> {
    read_u16_le(rom, disc.data_file_offset.saturating_add(usize::from(off)))
}

fn compute_env_vol(rom: &[u8], disc: &EarlyPsgDiscovery, ch: &mut ChParam, in_release: bool) -> u8 {
    let mut level = ch.env_level;
    let mut releasing = in_release;
    if !releasing && ch.gate_len != 0 {
        if ch.gate_cnt >= ch.gate_len {
            releasing = true;
        } else {
            ch.gate_cnt = ch.gate_cnt.wrapping_add(1);
        }
    }

    if releasing {
        let next_ptr_off = disc
            .env_tbl_off
            .wrapping_add(u16::from(ch.env_idx.wrapping_add(1)) * 2);
        let next_env = read_data_u16(rom, disc, next_ptr_off).unwrap_or(0);
        let rel_rate = read_data_u8(rom, disc, next_env.wrapping_sub(1)).unwrap_or(0x20);
        let (new_lvl, carry) = ch.env_level.overflowing_add(rel_rate);
        if carry {
            ch.note_done = 1;
            return 0;
        }
        ch.env_level = new_lvl;
        level = new_lvl;
    } else {
        for _ in 0..4 {
            let ptr_off = disc.env_tbl_off.wrapping_add(u16::from(ch.env_idx) * 2);
            let env_base = read_data_u16(rom, disc, ptr_off).unwrap_or(0);
            let cur = env_base.wrapping_add(u16::from(ch.env_pos));
            let rate = read_data_u8(rom, disc, cur).unwrap_or(0xff);
            if rate >= 0xfb {
                if rate == 0xff {
                    level = read_data_u8(rom, disc, cur.wrapping_sub(1)).unwrap_or(ch.env_level);
                    break;
                } else {
                    ch.env_pos = read_data_u8(rom, disc, cur.wrapping_add(1)).unwrap_or(0);
                    continue;
                }
            }
            let target = read_data_u8(rom, disc, cur.wrapping_add(1)).unwrap_or(0);
            let (new_acc, carry) = ch.env_acc.overflowing_add(rate);
            ch.env_acc = new_acc;
            if carry || new_acc == 0 {
                ch.env_acc = 0;
                ch.env_level = target;
                ch.env_pos = ch.env_pos.wrapping_add(2);
                level = target;
            } else if ch.env_level == target {
                level = target;
            } else if ch.env_level > target {
                let (sub, borrow) = ch.env_level.overflowing_sub(rate);
                if borrow || sub <= target {
                    level = target;
                } else {
                    ch.env_level = sub;
                    level = sub;
                }
            } else {
                let (add, ovf) = ch.env_level.overflowing_add(rate);
                if ovf || add >= target {
                    level = target;
                } else {
                    ch.env_level = add;
                    level = add;
                }
            }
            break;
        }
    }

    let lookup = |att: u8| -> u8 {
        rom.get(
            disc.drv_base
                .saturating_add(usize::from(disc.atten_tbl_off))
                .saturating_add(usize::from(att)),
        )
        .copied()
        .unwrap_or(0)
    };
    let r_vol = level
        .checked_add((ch.pan & 0x0f) << 4)
        .and_then(|v| v.checked_add(ch.atten))
        .map(lookup)
        .unwrap_or(0);
    let l_vol = ch
        .env_level
        .checked_add(ch.pan & 0xf0)
        .and_then(|v| v.checked_add(ch.atten))
        .map(lookup)
        .unwrap_or(0);
    ch.note_done = 1;
    (l_vol << 4) | (r_vol & 0x0f)
}

/// Synthesize one discovered track from an interleaved channel-mask PSG ROM to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_early_psg_track_wav(
    rom: &[u8],
    disc: &EarlyPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let max_ticks = vblank_max_ticks(max_seconds);

    let mut sink = PsgEventSink::new();
    for hw in 0..4u8 {
        let w_off = disc
            .data_file_offset
            .saturating_add(usize::from(disc.wave_tbl_off))
            .saturating_add(usize::from(hw) * 16);
        let wave: [u8; 16] = rom
            .get(w_off..w_off.saturating_add(16))
            .and_then(|s| s.try_into().ok())
            .unwrap_or(DEFAULT_SQUARE_WAVE);
        sink.load_wave(0, hw, &wave);
    }
    sink.push_waves(0);
    sink.write_port(0, 0x91, 0x0b);
    sink.write_port(0, 0x90, 0x0f);

    let mut active = true;
    let mut pc = track.seq_off;
    let mut ret_addr = 0u16;
    let mut loop1_cnt = 0u8;
    let mut loop2_cnt = 0u8;
    let mut base_dur = 1u8;
    let mut tempo = 1u8;
    let mut step_tick = 0u16;
    let mut ch_mask = 0u8;
    let mut slot_flags = 0u8;
    let mut chs = [ChParam::new(); 4];
    let mut loaded_wave = [0u8, 1, 2, 3];
    let mut voice_pos: Option<(usize, usize)> = None;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        if active {
            let target_ticks = u16::from(base_dur).saturating_mul(u16::from(tempo));
            if step_tick == 0 || step_tick >= target_ticks {
                step_tick = 0;
                let mut ops = 0usize;
                while ops < MAX_COMMANDS_PER_TICK && active {
                    ops += 1;
                    let Some(op) = read_data_u8(rom, disc, pc) else {
                        active = false;
                        break;
                    };
                    pc = pc.wrapping_add(1);
                    let lo = op & 0x0f;
                    let mask = op & 0xf0;
                    if lo == 0 || lo == 0x0d {
                        match mask {
                            0x00 | 0xc0..=0xf0 => {
                                base_dur = read_data_u8(rom, disc, pc).unwrap_or(1);
                                pc = pc.wrapping_add(1);
                            }
                            0x10 => {
                                tempo = read_data_u8(rom, disc, pc).unwrap_or(1);
                                pc = pc.wrapping_add(1);
                            }
                            0x20 => {
                                let Some(t) = read_data_u16(rom, disc, pc) else {
                                    active = false;
                                    break;
                                };
                                pc = t;
                            }
                            0x30 => {
                                let Some(t) = read_data_u16(rom, disc, pc) else {
                                    active = false;
                                    break;
                                };
                                ret_addr = pc.wrapping_add(2);
                                pc = t;
                            }
                            0x40 | 0x50 => {
                                let lim = read_data_u8(rom, disc, pc).unwrap_or(1);
                                loop1_cnt = loop1_cnt.wrapping_add(1);
                                if loop1_cnt == lim {
                                    loop1_cnt = 0;
                                    pc = pc.wrapping_add(3);
                                } else {
                                    let Some(t) = read_data_u16(rom, disc, pc.wrapping_add(1))
                                    else {
                                        active = false;
                                        break;
                                    };
                                    pc = t;
                                }
                            }
                            0x60 => {
                                pc = pc.wrapping_add(1);
                            }
                            0x70 => {
                                if ret_addr != 0 {
                                    pc = ret_addr;
                                    ret_addr = 0;
                                } else {
                                    active = false;
                                    for hw in 0..4u8 {
                                        sink.write_port(cycle, 0x88 + hw, 0);
                                    }
                                    break;
                                }
                            }
                            0x80 => {
                                ch_mask = read_data_u8(rom, disc, pc).unwrap_or(0);
                                pc = pc.wrapping_add(1);
                                chs = [ChParam::new(); 4];
                            }
                            0x90 => {
                                let fl = read_data_u8(rom, disc, pc).unwrap_or(0);
                                pc = pc.wrapping_add(1);
                                let mut sf = 0u8;
                                if (fl & 0x40) != 0 {
                                    sf |= 0x20;
                                }
                                if (fl & 0x10) != 0 {
                                    sf |= 0x80;
                                }
                                slot_flags = sf;
                            }
                            0xa0 | 0xb0 => {
                                let lim = read_data_u8(rom, disc, pc).unwrap_or(1);
                                loop2_cnt = loop2_cnt.wrapping_add(1);
                                if loop2_cnt == lim {
                                    loop2_cnt = 0;
                                    pc = pc.wrapping_add(3);
                                } else {
                                    let Some(t) = read_data_u16(rom, disc, pc.wrapping_add(1))
                                    else {
                                        active = false;
                                        break;
                                    };
                                    pc = t;
                                }
                            }
                            _ => {}
                        }
                    } else if lo == 1 {
                        ch_mask = read_data_u8(rom, disc, pc).unwrap_or(0);
                        pc = pc.wrapping_add(1);
                        chs = [ChParam::new(); 4];
                    } else if (0x02..=0x0c).contains(&lo) {
                        for (i, ch) in chs.iter_mut().enumerate() {
                            if (mask & (0x80 >> i)) != 0 {
                                let val = read_data_u8(rom, disc, pc).unwrap_or(0);
                                pc = pc.wrapping_add(1);
                                match lo {
                                    2 => ch.atten = val,
                                    3 => ch.transpose = val as i8,
                                    4 => ch.detune = val,
                                    5 => ch.env_idx = val,
                                    6 => ch.vib_idx = val,
                                    7 => ch.pan = val,
                                    8 => ch.tie_cnt = val,
                                    9 => ch.gate_len = val,
                                    0x0a..=0x0c => ch.wave_or_noise = val,
                                    _ => {}
                                }
                            }
                        }
                    } else if lo == 0x0e {
                        for (i, ch) in chs.iter_mut().enumerate() {
                            if (mask & (0x80 >> i)) != 0 {
                                let n = read_data_u8(rom, disc, pc).unwrap_or(0);
                                pc = pc.wrapping_add(1);
                                let is_ch3_noise = i == 3 && (slot_flags & 0x80) != 0;
                                if n == 0 {
                                    if is_ch3_noise {
                                        ch.wave_or_noise |= 0x80;
                                    } else {
                                        ch.note |= 0x80;
                                    }
                                } else {
                                    ch.note = n.wrapping_add(ch.transpose as u8);
                                    if is_ch3_noise {
                                        ch.wave_or_noise &= 0x7f;
                                    }
                                    if ch.tie_cnt > 0 {
                                        ch.tie_cnt -= 1;
                                    } else {
                                        ch.env_pos = 0;
                                        ch.env_acc = 0;
                                        ch.gate_cnt = 0;
                                        ch.vib_pos = 0;
                                        ch.env_level = 0xff;
                                        ch.note_done = 0;
                                    }
                                }
                            }
                        }
                        break;
                    } else {
                        active = false;
                        break;
                    }
                }
            }

            if active {
                let mut snd_ctrl = 0u8;
                for (i, ch) in chs.iter_mut().enumerate() {
                    if (ch_mask & (0x80 >> i)) == 0 {
                        ch.note = 0;
                        continue;
                    }
                    if ch.note == 0 {
                        continue;
                    }
                    // Ch1 voice PCM mode
                    if i == 1 && (slot_flags & 0x20) != 0 {
                        snd_ctrl |= 0x22;
                        if ch.note_done == 0 {
                            let v_idx = u16::from(ch.note).wrapping_mul(3);
                            let v_off = disc.voice_tbl_off.wrapping_add(v_idx);
                            if let (Some(so), Some(ss), Some(eo), Some(es)) = (
                                read_data_u16(rom, disc, v_off),
                                read_data_u8(rom, disc, v_off.wrapping_add(2)),
                                read_data_u16(rom, disc, v_off.wrapping_add(3)),
                                read_data_u8(rom, disc, v_off.wrapping_add(5)),
                            ) {
                                let start_seg =
                                    u16::from(((disc.data_seg >> 8) as u8).wrapping_add(ss)) << 8;
                                let end_seg =
                                    u16::from(((disc.data_seg >> 8) as u8).wrapping_add(es)) << 8;
                                let start_f = linear_seg_to_file_offset(rom.len(), start_seg)
                                    .map(|b| b.saturating_add(usize::from(so)));
                                let end_f = linear_seg_to_file_offset(rom.len(), end_seg)
                                    .map(|b| b.saturating_add(usize::from(eo)));
                                if let (Some(sf), Some(ef)) = (start_f, end_f) {
                                    if ef > sf && ef <= rom.len() {
                                        voice_pos = Some((sf, ef));
                                        sink.write_port(cycle, 0x94, 0x0f);
                                    }
                                }
                            }
                            ch.note_done = 1;
                        }
                        continue;
                    }

                    // Ch3 noise mode
                    if i == 3 && (slot_flags & 0x80) != 0 {
                        let mut period =
                            (u16::from(ch.note) << 3).wrapping_add(u16::from(ch.detune));
                        if ch.vib_idx != 0 {
                            let vb_ptr = disc.vib_tbl_off.wrapping_add(u16::from(ch.vib_idx) * 2);
                            let vb_base = read_data_u16(rom, disc, vb_ptr).unwrap_or(0);
                            let b = read_data_u8(
                                rom,
                                disc,
                                vb_base.wrapping_add(u16::from(ch.vib_pos)),
                            )
                            .unwrap_or(0x80);
                            if b != 0x80 {
                                let d = (b as i8) as i16 * 8;
                                period = period.wrapping_add(d as u16);
                                ch.vib_pos = ch.vib_pos.wrapping_add(1);
                            }
                        }
                        if ch.note_done == 0 {
                            sink.write_port(cycle, 0x8e, (ch.wave_or_noise & 0x7f) | 0x18);
                        }
                        let vol = compute_env_vol(rom, disc, ch, (ch.wave_or_noise & 0x80) != 0);
                        sink.write_port(cycle, 0x8b, vol);
                        sink.write_pitch(cycle, 3, period);
                        snd_ctrl |= 0x88;
                        continue;
                    }

                    // Standard PSG channel
                    let note_idx = usize::from(ch.note & 0x7f);
                    let mut period = read_u16_le(
                        rom,
                        disc.drv_base
                            .saturating_add(usize::from(disc.pitch_tbl_off))
                            .saturating_add(note_idx * 2),
                    )
                    .unwrap_or(0)
                    .wrapping_add(u16::from(ch.detune));

                    if ch.vib_idx != 0 {
                        let vb_ptr = disc.vib_tbl_off.wrapping_add(u16::from(ch.vib_idx) * 2);
                        let vb_base = read_data_u16(rom, disc, vb_ptr).unwrap_or(0);
                        let mut cur = vb_base.wrapping_add(u16::from(ch.vib_pos));
                        let mut b = read_data_u8(rom, disc, cur).unwrap_or(0x80);
                        if b == 0x80 {
                            let next = read_data_u8(rom, disc, cur.wrapping_add(1)).unwrap_or(0);
                            if next == 0xfe {
                                ch.vib_pos =
                                    read_data_u8(rom, disc, cur.wrapping_add(2)).unwrap_or(0);
                                cur = vb_base.wrapping_add(u16::from(ch.vib_pos));
                                b = read_data_u8(rom, disc, cur).unwrap_or(0);
                            } else {
                                ch.vib_pos = ch.vib_pos.saturating_sub(1);
                                b = read_data_u8(rom, disc, cur.wrapping_sub(1)).unwrap_or(0);
                            }
                        }
                        period = period.wrapping_add((b as i8) as i16 as u16);
                        ch.vib_pos = ch.vib_pos.wrapping_add(1);
                    }

                    if ch.note_done == 0 && loaded_wave[i] != ch.wave_or_noise {
                        loaded_wave[i] = ch.wave_or_noise;
                        let w_off = disc
                            .data_file_offset
                            .saturating_add(usize::from(disc.wave_tbl_off))
                            .saturating_add(usize::from(ch.wave_or_noise) << 4);
                        if let Some(wb) = rom.get(w_off..w_off.saturating_add(16)) {
                            let mut arr = [0u8; 16];
                            arr.copy_from_slice(wb);
                            sink.load_wave(cycle, i as u8, &arr);
                        }
                    }

                    let vol = if ch.note == 0x80 {
                        ch.note_done = 1;
                        0
                    } else {
                        compute_env_vol(rom, disc, ch, (ch.note & 0x80) != 0)
                    };
                    sink.write_port(cycle, 0x88 + i as u8, vol);
                    sink.write_pitch(cycle, i as u8, period);
                    snd_ctrl |= 1u8 << i;
                }
                sink.write_port(cycle, 0x90, snd_ctrl);
                step_tick = step_tick.wrapping_add(1);
            }
        }

        // Emit Ch2 HBlank PCM voice samples if active (159 scanlines per VBlank, 256 cycles/line)
        if let Some((mut cur, end)) = voice_pos {
            let mut line = 0u64;
            while line < 159 && cur < end && !sink.is_full() {
                if let Some(&sample) = rom.get(cur) {
                    sink.write_port(cycle.saturating_add(line * 256), 0x89, sample);
                }
                cur += 1;
                line += 1;
            }
            if cur >= end {
                voice_pos = None;
                sink.write_port(cycle.saturating_add(line * 256), 0x94, 0);
            } else {
                voice_pos = Some((cur, end));
            }
        }

        if !active && voice_pos.is_none() {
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

    fn build_synthetic_early_psg_rom() -> Vec<u8> {
        // 1 MiB ROM: drv_base = 0x40000 (seg 0x4000), data_seg = 0x5000 (file 0x50000).
        let mut rom = vec![0u8; 0x100000];
        let drv = 0x40000usize;
        let mut c = drv + 0x100;
        rom[c..c + INIT_SIG.len()].copy_from_slice(&INIT_SIG);
        c += INIT_SIG.len();
        rom[c..c + 3].copy_from_slice(&[0xb8, 0x00, 0x50]); // mov ax, 0x5000
        c += 3;
        rom[c..c + WAVE_COPY_PREFIX.len()].copy_from_slice(&WAVE_COPY_PREFIX);
        c += WAVE_COPY_PREFIX.len();
        rom[c..c + WAVE_COPY_TAIL.len()].copy_from_slice(&WAVE_COPY_TAIL);
        c += WAVE_COPY_TAIL.len();
        // Pitch ref @ 0x0800, atten ref @ 0x0900
        rom[c..c + 3].copy_from_slice(&PITCH_REF_PRE);
        c += 3;
        rom[c..c + 2].copy_from_slice(&0x0800u16.to_le_bytes());
        c += 2;
        rom[c..c + 3].copy_from_slice(&ATTEN_REF_PRE);
        c += 3;
        rom[c..c + 2].copy_from_slice(&0x0900u16.to_le_bytes());

        // Pitch table: note 24 -> 0x0600
        rom[drv + 0x0800 + 24 * 2..drv + 0x0800 + 25 * 2].copy_from_slice(&0x0600u16.to_le_bytes());
        // Atten table: 0..16 -> 0x0f, rest 0
        rom[drv + 0x0900..drv + 0x0910].fill(0x0f);

        // Data segment @ 0x50000
        let d = 0x50000usize;
        // Header: wave=0x0020, voice=0x0060, env=0x0070, vib=0x0080
        rom[d..d + 8].copy_from_slice(&[0x20, 0x00, 0x60, 0x00, 0x70, 0x00, 0x80, 0x00]);
        // Song 0 @ +8: slot=3, seq_off=0x0100
        rom[d + 8..d + 11].copy_from_slice(&[0x03, 0x00, 0x01]);
        // Wave 0..3 @ +0x20
        for ch in 0..4 {
            rom[d + 0x20 + ch * 16..d + 0x20 + (ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
        // Env 0 @ +0x70 -> offset 0x0074: [0x00, 0x00, 0xff] (instant atten 0, hold)
        rom[d + 0x70..d + 0x72].copy_from_slice(&0x0074u16.to_le_bytes());
        rom[d + 0x72..d + 0x74].copy_from_slice(&0x0078u16.to_le_bytes());
        rom[d + 0x74..d + 0x78].copy_from_slice(&[0x00, 0x00, 0xff, 0x20]);

        // Sequence @ 0x0100: mask 0x80 (ch0), dur=1, tempo=30, note ch0=24, stop (0x70)
        rom[d + 0x100..d + 0x109]
            .copy_from_slice(&[0x80, 0x80, 0x00, 0x01, 0x10, 30, 0x8e, 24, 0x70]);
        rom
    }

    #[test]
    fn early_psg_discovers_and_renders_audible_wav() {
        let rom = build_synthetic_early_psg_rom();
        let disc = discover_early_psg(&rom).expect("should discover early_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_early_psg_track_wav(&rom, &disc, 0, 1.0).expect("should render wav");
        assert_eq!(&wav[..4], b"RIFF");
        let (samples, _) = wav[44..].as_chunks::<2>();
        let peak = samples
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
