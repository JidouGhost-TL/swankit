//! Banked ROM0 (`OUT 0xC2`) 4-channel PSG sound driver.
//!
//! Architecture:
//! - 4-channel BGM and 4-channel SFX song tables stored in the driver code
//!   segment as 4-byte records `(offset: u16, rom0_bank: u16)`, addressed via
//!   `OUT 0xC2, bank` into segment `0x2000` (`(bank % nbanks) * 0x10000 + off`).
//! - Each song begins with a 13-byte header: four `u16` relative channel stream
//!   offsets, four `u8` initial channel flags (bit 7 = active), and an initial
//!   `0x90` channel-enable mask.
//! - BGM steps on a 16-bit tempo accumulator (`acc += tempo_step`, default
//!   `0x1000` = 1:1 with VBlank); SFX steps every VBlank (75 Hz).
//! - Bytecode supports notes `0x00..=0x7E` + `dur`, rest `0x7F` + `dur`, and
//!   58 control opcodes (`0x80..=0xB9`) for waveforms, stereo attack/release
//!   envelopes, pitch/volume/pan LFOs, nested loops, pitch/volume slides,
//!   Ch3 hardware sweep, and Ch4 LFSR noise.

use crate::drivers::common::{
    find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink, DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Banked table loader signature: `shl bx, 1; shl bx, 1; add bx, ax; mov ax, cs:[bx+2]; out 0xc2, al`.
const BANK_TBL_SIG: [u8; 12] = [
    0xd1, 0xe3, 0xd1, 0xe3, 0x03, 0xd8, 0x2e, 0x8b, 0x47, 0x02, 0xe6, 0xc2,
];

/// Pitch-table lookup signature: `mov bl, al; shl bx, 1; mov bx, es:[bx + imm16]`.
const PITCH_SIG: [u8; 7] = [0x8a, 0xd8, 0xd1, 0xe3, 0x26, 0x8b, 0x9f];

/// Wave-table pointer loader: `pop ax; mov bx, imm16; mov bx, cs:[bx]; and ax, 0xff`.
const WAVE_PTR_PRE: [u8; 2] = [0x58, 0xbb];
const WAVE_PTR_POST: [u8; 6] = [0x2e, 0x8b, 0x1f, 0x25, 0xff, 0x00];

const MAX_COMMANDS_PER_TICK: usize = 256;
const MAX_TRACKS_PER_TABLE: usize = 256;
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX song in a banked-sequence PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BankedSeqTrack {
    pub index: usize,
    pub is_sfx: bool,
    pub bank: u8,
    pub offset: u16,
    pub file_offset: usize,
    pub ch_offs: [u16; 4],
    pub ch_flags: [u8; 4],
    pub ctrl_mask: u8,
}

/// Complete discovery result for a banked ROM0 4-channel PSG ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BankedSeqPsgDiscovery {
    pub drv_base: usize,
    pub pitch_tbl_off: u16,
    pub wave_tbl_off: u16,
    pub atk_env_tbl_off: u16,
    pub pitch_lfo_tbl_off: u16,
    pub rel_env_tbl_off: u16,
    pub pan_lfo_tbl_off: u16,
    pub vol_lfo_tbl_off: u16,
    pub tracks: Vec<BankedSeqTrack>,
}

impl BankedSeqPsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let mut chs = Vec::with_capacity(4);
            for c in 0..4u8 {
                if (t.ch_flags[usize::from(c)] & 0x80) != 0 {
                    chs.push(c);
                }
            }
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
                offset: t.file_offset,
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

fn find_wave_ptr_header(seg: &[u8]) -> Option<u16> {
    let mut pos = 0usize;
    while pos + 10 <= seg.len() {
        let rel = find_subslice(&seg[pos..], &WAVE_PTR_PRE)?;
        let hit = pos + rel;
        let post_off = hit + 4;
        if post_off + WAVE_PTR_POST.len() <= seg.len()
            && seg[post_off..post_off + WAVE_PTR_POST.len()] == WAVE_PTR_POST
        {
            return read_u16_le(seg, hit + 2);
        }
        pos = hit + 1;
    }
    None
}

/// True when a channel stream stops (`0x80`/`0x81`) without playing any audible note
/// (including volume-0 mute stubs such as `9F 00 ... <note> <dur> 81`).
fn is_channel_immediate_stop(rom: &[u8], song_file: usize, ch_rel: u16, hw_ch: u8) -> bool {
    let mut pos = song_file.saturating_add(usize::from(ch_rel));
    let mut vol_l = 0x0fu8;
    let mut vol_r = 0x0fu8;
    for _ in 0..24 {
        let Some(&op) = rom.get(pos) else {
            return true;
        };
        if op < 0x7f {
            if vol_l > 0 || vol_r > 0 {
                return false;
            }
            pos = pos.saturating_add(2);
            continue;
        }
        if op == 0x7f {
            pos = pos.saturating_add(2);
            continue;
        }
        let arg1 = rom.get(pos.saturating_add(1)).copied().unwrap_or(0);
        match op {
            0x80 | 0x81 => return true,
            0x87 => {
                vol_l = arg1 & 0x0f;
                pos = pos.saturating_add(2);
            }
            0x88 => {
                vol_r = arg1 & 0x0f;
                pos = pos.saturating_add(2);
            }
            0x9f => {
                vol_l = arg1 & 0x0f;
                vol_r = arg1 & 0x0f;
                pos = pos.saturating_add(2);
            }
            0x82..=0x86
            | 0x8b
            | 0x8d..=0x91
            | 0x9c..=0x9e
            | 0xa0
            | 0xab
            | 0xac
            | 0xad => pos = pos.saturating_add(2),
            0x93 => {
                let step = match hw_ch {
                    2 => 5,
                    3 => 2,
                    _ => 1,
                };
                pos = pos.saturating_add(step);
            }
            0xae => pos = pos.saturating_add(3),
            0xa6 | 0xb3 | 0xb6 | 0xb9 => pos = pos.saturating_add(4),
            0xa4 | 0xa5 => return false,
            _ => pos = pos.saturating_add(1),
        }
    }
    false
}

fn scan_table(
    rom: &[u8],
    drv_base: usize,
    tbl_off: u16,
    max_entries: usize,
    is_sfx: bool,
    out: &mut Vec<BankedSeqTrack>,
) {
    let nbanks = rom.len() / 0x10000;
    if nbanks == 0 {
        return;
    }
    let limit = max_entries.min(MAX_TRACKS_PER_TABLE);
    for i in 0..limit {
        let ep = drv_base
            .saturating_add(usize::from(tbl_off))
            .saturating_add(i * 4);
        let Some(off) = read_u16_le(rom, ep) else {
            break;
        };
        let Some(bank_word) = read_u16_le(rom, ep + 2) else {
            break;
        };
        if bank_word > 0xff || (bank_word == 0 && off == 0) {
            break;
        }
        let bank = bank_word as u8;
        let file_off = (usize::from(bank) % nbanks)
            .saturating_mul(0x10000)
            .saturating_add(usize::from(off));
        if file_off.saturating_add(13) > rom.len() {
            break;
        }
        let (Some(c0), Some(c1), Some(c2), Some(c3)) = (
            read_u16_le(rom, file_off),
            read_u16_le(rom, file_off + 2),
            read_u16_le(rom, file_off + 4),
            read_u16_le(rom, file_off + 6),
        ) else {
            break;
        };
        let ch_offs = [c0, c1, c2, c3];
        let ch_flags = [
            rom[file_off + 8],
            rom[file_off + 9],
            rom[file_off + 10],
            rom[file_off + 11],
        ];
        let ctrl_mask = rom[file_off + 12];
        if ctrl_mask > 0x8f {
            break;
        }
        let mut any_audible = false;
        for c in 0..4usize {
            if (ch_flags[c] & 0x80) != 0
                && !is_channel_immediate_stop(rom, file_off, ch_offs[c], c as u8)
            {
                any_audible = true;
                break;
            }
        }
        if !any_audible {
            continue;
        }
        out.push(BankedSeqTrack {
            index: i,
            is_sfx,
            bank,
            offset: off,
            file_offset: file_off,
            ch_offs,
            ch_flags,
            ctrl_mask,
        });
    }
}

/// Attempt to discover a banked ROM0 (`OUT 0xC2`) 4-channel PSG driver in `rom`.
pub fn discover_banked_seq_psg(rom: &[u8]) -> Result<BankedSeqPsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for banked PSG driver".into()));
    }
    let mut search_pos = 0usize;
    let mut visited_bases = Vec::new();
    while search_pos + BANK_TBL_SIG.len() <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_pos..], &BANK_TBL_SIG) else {
            break;
        };
        let hit = search_pos + rel;
        search_pos = hit + 1;

        let drv_base = hit & !0xffff;
        if visited_bases.contains(&drv_base) {
            continue;
        }
        visited_bases.push(drv_base);

        let Some(seg) = rom.get(drv_base..drv_base.saturating_add(0x10000).min(rom.len())) else {
            continue;
        };
        let code_slice = &seg[..seg.len().min(0x2800)];

        // Collect all distinct table offsets referenced by `B8 <lo> <hi> + BANK_TBL_SIG` in code.
        let mut tbl_offs = Vec::new();
        let mut p = 3usize;
        while p + BANK_TBL_SIG.len() <= code_slice.len() {
            let Some(r) = find_subslice(&code_slice[p..], &BANK_TBL_SIG) else {
                break;
            };
            let pos = p + r;
            if pos >= 3 && code_slice[pos - 3] == 0xb8 {
                if let Some(t) = read_u16_le(code_slice, pos - 2) {
                    if !tbl_offs.contains(&t) {
                        tbl_offs.push(t);
                    }
                }
            }
            p = pos + 1;
        }
        if tbl_offs.is_empty() {
            continue;
        }

        let Some(pitch_hit) = find_subslice(code_slice, &PITCH_SIG) else {
            continue;
        };
        let Some(pitch_tbl_off) = read_u16_le(code_slice, pitch_hit + PITCH_SIG.len()) else {
            continue;
        };
        let Some(ptr_hdr_off) = find_wave_ptr_header(code_slice) else {
            continue;
        };
        let hdr_base = usize::from(ptr_hdr_off);
        let (
            Some(wave_tbl_off),
            Some(atk_env_tbl_off),
            Some(pitch_lfo_tbl_off),
            Some(rel_env_tbl_off),
            Some(pan_lfo_tbl_off),
            Some(vol_lfo_tbl_off),
        ) = (
            read_u16_le(seg, hdr_base),
            read_u16_le(seg, hdr_base.saturating_add(4)),
            read_u16_le(seg, hdr_base.saturating_add(8)),
            read_u16_le(seg, hdr_base.saturating_add(12)),
            read_u16_le(seg, hdr_base.saturating_add(16)),
            read_u16_le(seg, hdr_base.saturating_add(20)),
        )
        else {
            continue;
        };

        let bgm_tbl = tbl_offs[0];
        let sfx_tbl = tbl_offs.get(1).copied();
        let bgm_max = match sfx_tbl {
            Some(s) if s > bgm_tbl => usize::from(s - bgm_tbl) / 4,
            _ => MAX_TRACKS_PER_TABLE,
        };

        let mut tracks = Vec::new();
        scan_table(rom, drv_base, bgm_tbl, bgm_max, false, &mut tracks);
        if let Some(sfx) = sfx_tbl {
            scan_table(rom, drv_base, sfx, MAX_TRACKS_PER_TABLE, true, &mut tracks);
        }

        if !tracks.is_empty() {
            return Ok(BankedSeqPsgDiscovery {
                drv_base,
                pitch_tbl_off,
                wave_tbl_off,
                atk_env_tbl_off,
                pitch_lfo_tbl_off,
                rel_env_tbl_off,
                pan_lfo_tbl_off,
                vol_lfo_tbl_off,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no banked ROM0 4-channel PSG driver found".into(),
    ))
}

#[derive(Clone)]
struct ChState {
    flags: u8,
    pos: u16,
    timer: u8,
    base_period: u16,
    last_note: u8,
    transpose: i8,
    detune: i8,
    env_state: u8,
    env_vol_lr: u8,
    ch_vol_lr: u8,
    l_atk_idx: u8,
    r_atk_idx: u8,
    l_rel_idx: u8,
    r_rel_idx: u8,
    l_env_pos: u8,
    r_env_pos: u8,
    pitch_lfo_idx: u8,
    pitch_lfo_pos: u8,
    vol_lfo_l: u8,
    vol_lfo_r: u8,
    vol_lfo_l_pos: u8,
    vol_lfo_r_pos: u8,
    vol_lfo_mul: u8,
    pan_lfo_idx: u8,
    pan_lfo_pos: u8,
    pan_lfo_val: u8,
    pan_atten: u8,
    slide_cnt: u8,
    slide_step: i16,
    slide_acc: i16,
    loop_starts: [u16; 4],
    loop_ends: [u16; 4],
    loop_cnts: [u8; 4],
    mark_pos: u16,
    noise_retrig: bool,
    rest_flag: u8,
}

impl ChState {
    fn new(flags: u8) -> Self {
        Self {
            flags,
            pos: 0,
            timer: 1,
            base_period: 0,
            last_note: 0xff,
            transpose: 0,
            detune: 0,
            env_state: 0,
            env_vol_lr: 0xff,
            ch_vol_lr: 0xff,
            l_atk_idx: 0,
            r_atk_idx: 0,
            l_rel_idx: 0,
            r_rel_idx: 0,
            l_env_pos: 0,
            r_env_pos: 0,
            pitch_lfo_idx: 0,
            pitch_lfo_pos: 0,
            vol_lfo_l: 0,
            vol_lfo_r: 0,
            vol_lfo_l_pos: 0,
            vol_lfo_r_pos: 0,
            vol_lfo_mul: 0xff,
            pan_lfo_idx: 0,
            pan_lfo_pos: 0,
            pan_lfo_val: 0xff,
            pan_atten: 0,
            slide_cnt: 0,
            slide_step: 0,
            slide_acc: 0,
            loop_starts: [0; 4],
            loop_ends: [0; 4],
            loop_cnts: [0; 4],
            mark_pos: 0,
            noise_retrig: false,
            rest_flag: 1,
        }
    }
}

fn read_drv_u8(rom: &[u8], base: usize, off: u16) -> Option<u8> {
    rom.get(base.saturating_add(usize::from(off))).copied()
}

fn read_drv_u16(rom: &[u8], base: usize, off: u16) -> Option<u16> {
    read_u16_le(rom, base.saturating_add(usize::from(off)))
}

fn step_cs_table(rom: &[u8], drv_base: usize, tbl_off: u16, idx: u8, pos: &mut u8) -> u8 {
    let entry_ptr = read_drv_u16(rom, drv_base, tbl_off.wrapping_add(u16::from(idx) * 2))
        .unwrap_or(0);
    let stream_base = tbl_off.wrapping_add(entry_ptr);
    for _ in 0..4 {
        let b = read_drv_u8(rom, drv_base, stream_base.wrapping_add(u16::from(*pos))).unwrap_or(0);
        if b == 0x80 {
            let loop_to =
                read_drv_u8(rom, drv_base, stream_base.wrapping_add(u16::from(*pos) + 1))
                    .unwrap_or(0);
            *pos = loop_to;
        } else {
            *pos = pos.wrapping_add(1);
            return b;
        }
    }
    0
}

/// Synthesize one discovered track from a banked ROM0 PSG ROM to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_banked_seq_psg_track_wav(
    rom: &[u8],
    disc: &BankedSeqPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let max_ticks = vblank_max_ticks(max_seconds);

    let mut chs: [ChState; 4] = std::array::from_fn(|i| ChState::new(track.ch_flags[i]));
    let mut sink = PsgEventSink::new();
    for c in 0..4u8 {
        sink.load_wave(0, c, &DEFAULT_SQUARE_WAVE);
    }
    sink.push_waves(0);
    sink.write_port(0, 0x91, 0x0f);
    let mut snd_ctrl = track.ctrl_mask;
    sink.write_port(0, 0x90, snd_ctrl);

    let mut tempo_acc = 0u16;
    let mut tempo_prev_hi = 0u8;
    let mut tempo_step = 0x1000u16;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        let step_timer = if track.is_sfx {
            true
        } else {
            tempo_acc = tempo_acc.wrapping_add(tempo_step);
            let hi = (tempo_acc >> 8) as u8 & 0xf0;
            if hi != tempo_prev_hi {
                tempo_prev_hi = hi;
                true
            } else {
                false
            }
        };

        for (ch_idx, st) in chs.iter_mut().enumerate() {
            if (st.flags & 0x80) == 0 {
                continue;
            }
            let stream_base = track
                .file_offset
                .saturating_add(usize::from(track.ch_offs[ch_idx]));

            if step_timer {
                st.timer = st.timer.wrapping_sub(1);
            }

            if st.timer == 0 {
                let mut ops = 0usize;
                while ops < MAX_COMMANDS_PER_TICK && (st.flags & 0x80) != 0 {
                    ops += 1;
                    let cur_off = stream_base.saturating_add(usize::from(st.pos));
                    let Some(&op) = rom.get(cur_off) else {
                        st.flags = 0;
                        break;
                    };
                    if op < 0x80 {
                        if op == 0x7f {
                            st.env_state = 0x11;
                            st.l_env_pos = 0;
                            st.r_env_pos = 0;
                            st.flags &= 0xe7;
                            if (st.rest_flag & 0x0f) != 0 {
                                st.env_vol_lr = 0;
                            }
                        } else {
                            st.rest_flag &= 0xf0;
                            if (st.flags & 0x10) == 0 {
                                st.env_state &= 0x0f;
                                st.l_env_pos = 0;
                                st.pitch_lfo_pos = 0;
                                st.slide_acc = 0;
                                st.last_note = 0xff;
                            }
                            st.flags &= 0xef;
                            if (st.flags & 0x08) == 0 {
                                st.env_state &= 0xf0;
                                st.r_env_pos = 0;
                                st.pitch_lfo_pos = 0;
                            }
                            st.flags &= 0xf7;

                            let note = (i16::from(op) + i16::from(st.transpose)).clamp(0, 0x7e) as u8;
                            let period = read_drv_u16(
                                rom,
                                disc.drv_base,
                                disc.pitch_tbl_off.wrapping_add(u16::from(note) * 2),
                            )
                            .unwrap_or(0);
                            if note != st.last_note {
                                st.last_note = note;
                                st.base_period = period;
                            }
                            st.flags &= 0xe7;
                        }
                        st.timer = rom.get(cur_off.saturating_add(1)).copied().unwrap_or(1);
                        st.pos = st.pos.wrapping_add(2);
                        break;
                    }

                    let arg1 = rom.get(cur_off.saturating_add(1)).copied().unwrap_or(0);
                    let arg2 = rom.get(cur_off.saturating_add(2)).copied().unwrap_or(0);
                    let arg3 = rom.get(cur_off.saturating_add(3)).copied().unwrap_or(0);
                    match op {
                        0x80 | 0x81 => {
                            st.flags = 0;
                            sink.write_port(cycle, 0x88 + ch_idx as u8, 0);
                            snd_ctrl &= !(1u8 << ch_idx);
                            sink.write_port(cycle, 0x90, snd_ctrl);
                            break;
                        }
                        0x82 => {
                            let w_off = disc
                                .drv_base
                                .saturating_add(usize::from(disc.wave_tbl_off))
                                .saturating_add(usize::from(arg1) << 4);
                            if let Some(wb) = rom.get(w_off..w_off.saturating_add(16)) {
                                let mut arr = [0u8; 16];
                                arr.copy_from_slice(wb);
                                sink.load_wave(cycle, ch_idx as u8, &arr);
                            }
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x83 => {
                            st.l_atk_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x84 => {
                            st.r_atk_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x85 => {
                            st.l_rel_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x86 => {
                            st.r_rel_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x87 => {
                            st.ch_vol_lr = ((arg1 & 0x0f) << 4) | (st.ch_vol_lr & 0x0f);
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x88 => {
                            st.ch_vol_lr = (st.ch_vol_lr & 0xf0) | (arg1 & 0x0f);
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x89 => {
                            st.flags |= 0x08;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x8a => {
                            st.flags |= 0x10;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x8b => {
                            let depth = usize::from(st.flags & 3);
                            st.loop_cnts[depth] = arg1;
                            st.loop_starts[depth] = st.pos.wrapping_add(2);
                            let next_depth = ((depth + 1) & 3) as u8;
                            st.flags = (st.flags & 0xfc) | next_depth;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x8c => {
                            let depth = usize::from((st.flags & 3).wrapping_sub(1) & 3);
                            st.loop_ends[depth] = st.pos.wrapping_add(1);
                            st.loop_cnts[depth] = st.loop_cnts[depth].wrapping_sub(1);
                            if st.loop_cnts[depth] == 0 {
                                st.flags = (st.flags & 0xfc) | (depth as u8);
                                st.pos = st.pos.wrapping_add(1);
                            } else {
                                st.pos = st.loop_starts[depth];
                            }
                        }
                        0x8d => {
                            st.transpose = arg1 as i8;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x8e => {
                            st.detune = arg1 as i8;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x8f => {
                            st.pitch_lfo_idx = arg1;
                            st.flags |= 0x04;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x90 => {
                            st.vol_lfo_l = arg1 | 0x80;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x91 => {
                            st.vol_lfo_r = arg1 | 0x80;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x92 => {
                            st.flags &= 0xbf;
                            snd_ctrl &= !(1u8 << (ch_idx + 4));
                            sink.write_port(cycle, 0x90, snd_ctrl);
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x93 => {
                            st.flags |= 0x40;
                            match ch_idx {
                                2 => {
                                    sink.write_port(cycle, 0x90, snd_ctrl & 0xbf);
                                    sink.write_port(cycle, 0x8d, arg1);
                                    sink.write_port(cycle, 0x8c, arg1);
                                    let sw_p = u16::from_le_bytes([arg2, arg3]);
                                    sink.write_pitch(cycle, 2, sw_p);
                                    snd_ctrl |= 0x40;
                                    sink.write_port(cycle, 0x90, snd_ctrl);
                                    st.pos = st.pos.wrapping_add(5);
                                }
                                3 => {
                                    st.noise_retrig = (arg1 & 0x08) != 0;
                                    sink.write_port(cycle, 0x8e, (arg1 & 7) | 0x18);
                                    snd_ctrl |= 0x80;
                                    sink.write_port(cycle, 0x90, snd_ctrl);
                                    st.pos = st.pos.wrapping_add(2);
                                }
                                _ => {
                                    st.pos = st.pos.wrapping_add(1);
                                }
                            }
                        }
                        0x94 => {
                            st.flags |= 0x04;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x95 => {
                            st.flags &= 0xfb;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x96 => {
                            st.vol_lfo_l |= 0x80;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x97 => {
                            st.vol_lfo_r |= 0x80;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x98 => {
                            st.vol_lfo_l &= 0x7f;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x99 => {
                            st.vol_lfo_r &= 0x7f;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x9a => {
                            let depth = usize::from((st.flags & 3).wrapping_sub(1) & 3);
                            if st.loop_cnts[depth] == 1 {
                                st.pos = st.loop_ends[depth];
                            } else {
                                st.pos = st.pos.wrapping_add(1);
                            }
                        }
                        0x9b => {
                            st.mark_pos = st.pos;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0x9c => {
                            st.pan_lfo_idx = arg1 | 0x80;
                            st.pan_lfo_pos = 0;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x9d => {
                            st.l_atk_idx = arg1;
                            st.r_atk_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x9e => {
                            st.l_rel_idx = arg1;
                            st.r_rel_idx = arg1;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0x9f => {
                            let v = arg1 & 0x0f;
                            st.ch_vol_lr = (v << 4) | v;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0xa0 => {
                            st.vol_lfo_l = arg1 | 0x80;
                            st.vol_lfo_r = arg1 | 0x80;
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0xa1 => {
                            st.flags |= 0x18;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xa2 => {
                            st.pan_lfo_idx |= 0x80;
                            st.pan_lfo_pos = 0;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xa3 => {
                            st.pan_lfo_idx &= 0x7f;
                            st.pan_lfo_val = 0xff;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xa4 => {
                            st.pos = 0;
                        }
                        0xa5 => {
                            st.pos = st.mark_pos;
                        }
                        0xa6 => {
                            st.slide_step = i16::from_le_bytes([arg1, arg2]);
                            st.slide_cnt = arg3;
                            st.flags |= 0x20;
                            st.pos = st.pos.wrapping_add(4);
                        }
                        0xa7 => {
                            st.flags |= 0x20;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xa8 => {
                            st.flags &= 0xdf;
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xa9 => {
                            st.transpose = st.transpose.saturating_add(1).min(0x7e);
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xaa => {
                            st.transpose = st.transpose.saturating_sub(1).max(-0x7b);
                            st.pos = st.pos.wrapping_add(1);
                        }
                        0xab => {
                            st.pan_atten = if (arg1 & 0x10) == 0 {
                                0x0fu8.saturating_sub(arg1) & 0x0f
                            } else {
                                (arg1 & 0x0f) << 4
                            };
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0xac => {
                            st.transpose = st.transpose.saturating_add(arg1 as i8).min(0x7e);
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0xad => {
                            st.transpose = st.transpose.saturating_sub(arg1 as i8).max(-0x7b);
                            st.pos = st.pos.wrapping_add(2);
                        }
                        0xae => {
                            tempo_step = u16::from_le_bytes([arg1, arg2]);
                            st.pos = st.pos.wrapping_add(3);
                        }
                        0xb3 | 0xb6 | 0xb9 => {
                            st.pos = st.pos.wrapping_add(4);
                        }
                        _ => {
                            st.pos = st.pos.wrapping_add(1);
                        }
                    }
                }
            }

            if (st.flags & 0x80) == 0 {
                continue;
            }

            // Pitch LFO
            if (st.flags & 0x04) != 0 {
                let d = step_cs_table(
                    rom,
                    disc.drv_base,
                    disc.pitch_lfo_tbl_off,
                    st.pitch_lfo_idx,
                    &mut st.pitch_lfo_pos,
                ) as i8;
                let np = (i32::from(st.base_period) + i32::from(d)).clamp(0x80, 0x7f8) as u16;
                st.base_period = np;
            }

            // Volume LFO (L and R)
            if (st.vol_lfo_l & 0x80) != 0 {
                let v = step_cs_table(
                    rom,
                    disc.drv_base,
                    disc.vol_lfo_tbl_off,
                    st.vol_lfo_l & 0x7f,
                    &mut st.vol_lfo_l_pos,
                );
                st.vol_lfo_mul = ((v & 0x0f) << 4) | (st.vol_lfo_mul & 0x0f);
            }
            if (st.vol_lfo_r & 0x80) != 0 {
                let v = step_cs_table(
                    rom,
                    disc.drv_base,
                    disc.vol_lfo_tbl_off,
                    st.vol_lfo_r & 0x7f,
                    &mut st.vol_lfo_r_pos,
                );
                st.vol_lfo_mul = (st.vol_lfo_mul & 0xf0) | (v & 0x0f);
            }

            // Pan LFO
            if (st.pan_lfo_idx & 0x80) != 0 {
                let raw = step_cs_table(
                    rom,
                    disc.drv_base,
                    disc.pan_lfo_tbl_off,
                    st.pan_lfo_idx & 0x7f,
                    &mut st.pan_lfo_pos,
                );
                st.pan_lfo_val = match raw & 0x30 {
                    0x00 => 0xff,
                    0x10 => (raw & 0x0f) | 0xf0,
                    _ => ((raw & 0x0f) << 4) | 0x0f,
                };
            }

            // Attack / release envelopes
            let l_tbl = if (st.env_state & 0xf0) == 0 {
                disc.atk_env_tbl_off
            } else {
                disc.rel_env_tbl_off
            };
            let l_idx = if (st.env_state & 0xf0) == 0 {
                st.l_atk_idx
            } else {
                st.l_rel_idx
            };
            let lv = step_cs_table(rom, disc.drv_base, l_tbl, l_idx, &mut st.l_env_pos) & 0x0f;
            st.env_vol_lr = (lv << 4) | (st.env_vol_lr & 0x0f);

            let r_tbl = if (st.env_state & 0x0f) == 0 {
                disc.atk_env_tbl_off
            } else {
                disc.rel_env_tbl_off
            };
            let r_idx = if (st.env_state & 0x0f) == 0 {
                st.r_atk_idx
            } else {
                st.r_rel_idx
            };
            let rv = step_cs_table(rom, disc.drv_base, r_tbl, r_idx, &mut st.r_env_pos) & 0x0f;
            st.env_vol_lr = (st.env_vol_lr & 0xf0) | rv;

            // Combine volume stages (matches driver 0x0e7a..0x1021)
            let calc_side = |env_n: u8, ch_n: u8, pan_att: u8, pan_lfo: u8, vol_lfo: u8| -> u8 {
                let c_sub = ch_n.saturating_sub(pan_att);
                let prod = u32::from(env_n + 1)
                    * u32::from(c_sub + 1)
                    * u32::from(pan_lfo)
                    * 16u32;
                let s1 = ((prod >> 12) & 0x0f) as u16;
                ((s1 * u16::from(vol_lfo + 1)) >> 4).min(0x0f) as u8
            };
            let out_l = calc_side(
                st.env_vol_lr >> 4,
                st.ch_vol_lr >> 4,
                st.pan_atten >> 4,
                st.pan_lfo_val >> 4,
                st.vol_lfo_mul >> 4,
            );
            let out_r = calc_side(
                st.env_vol_lr & 0x0f,
                st.ch_vol_lr & 0x0f,
                st.pan_atten & 0x0f,
                st.pan_lfo_val & 0x0f,
                st.vol_lfo_mul & 0x0f,
            );

            // Pitch + detune + slide
            if st.slide_cnt > 0 {
                st.slide_cnt -= 1;
                st.slide_acc = st.slide_acc.wrapping_add(st.slide_step);
            }
            let pitch = (i32::from(st.base_period)
                + i32::from(st.detune)
                + i32::from(st.slide_acc >> 4))
            .clamp(0, 0x7ff) as u16;

            if ch_idx == 3 && st.noise_retrig {
                sink.write_port(cycle, 0x8e, 0x18);
            }
            sink.write_pitch(cycle, ch_idx as u8, pitch);
            sink.write_port(cycle, 0x88 + ch_idx as u8, (out_l << 4) | out_r);
        }

        if !chs.iter().any(|c| (c.flags & 0x80) != 0) {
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

    fn build_synthetic_banked_seq_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000]; // 2 banks (bank 0 = seq, bank 1 = driver)
        let drv = 0x10000usize;
        let mut c = drv + 0x100;
        // BGM table loader @ 0x2000
        rom[c..c + 3].copy_from_slice(&[0xb8, 0x00, 0x20]);
        c += 3;
        rom[c..c + BANK_TBL_SIG.len()].copy_from_slice(&BANK_TBL_SIG);
        c += BANK_TBL_SIG.len();
        // Pitch table @ 0x1800
        rom[c..c + PITCH_SIG.len()].copy_from_slice(&PITCH_SIG);
        c += PITCH_SIG.len();
        rom[c..c + 2].copy_from_slice(&0x1800u16.to_le_bytes());
        c += 2;
        // Wave ptr header @ 0x1f00
        rom[c..c + 2].copy_from_slice(&WAVE_PTR_PRE);
        c += 2;
        rom[c..c + 2].copy_from_slice(&0x1f00u16.to_le_bytes());
        c += 2;
        rom[c..c + WAVE_PTR_POST.len()].copy_from_slice(&WAVE_PTR_POST);

        // Ptr header @ 0x1f00
        rom[drv + 0x1f00..drv + 0x1f02].copy_from_slice(&0x1900u16.to_le_bytes()); // wave
        rom[drv + 0x1f04..drv + 0x1f06].copy_from_slice(&0x1a00u16.to_le_bytes()); // atk env
        rom[drv + 0x1f08..drv + 0x1f0a].copy_from_slice(&0x1a20u16.to_le_bytes()); // pitch lfo
        rom[drv + 0x1f0c..drv + 0x1f0e].copy_from_slice(&0x1a00u16.to_le_bytes()); // rel env
        rom[drv + 0x1f10..drv + 0x1f12].copy_from_slice(&0x1a20u16.to_le_bytes()); // pan lfo
        rom[drv + 0x1f14..drv + 0x1f16].copy_from_slice(&0x1a00u16.to_le_bytes()); // vol lfo

        // Pitch table note 36 = 0x0600
        rom[drv + 0x1800 + 36 * 2..drv + 0x1800 + 37 * 2].copy_from_slice(&0x0600u16.to_le_bytes());
        // Wave 0
        rom[drv + 0x1900..drv + 0x1910].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        // Env 0: offset 2 -> [0x0f, 0x80, 0x00]
        rom[drv + 0x1a00..drv + 0x1a02].copy_from_slice(&2u16.to_le_bytes());
        rom[drv + 0x1a02..drv + 0x1a05].copy_from_slice(&[0x0f, 0x80, 0x00]);
        // Zero LFO 0: offset 2 -> [0x00, 0x80, 0x00]
        rom[drv + 0x1a20..drv + 0x1a22].copy_from_slice(&2u16.to_le_bytes());
        rom[drv + 0x1a22..drv + 0x1a25].copy_from_slice(&[0x00, 0x80, 0x00]);

        // BGM table @ 0x2000: song 0 at bank 0, off 0x0100; sentinel 0xffff
        rom[drv + 0x2000..drv + 0x2004].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        rom[drv + 0x2004..drv + 0x2008].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);

        // Song 0 in bank 0 @ 0x0100: ch0 @ +13, active=0x80, ctrl=0x01
        let s = 0x0100usize;
        rom[s..s + 8].copy_from_slice(&[13, 0, 13, 0, 13, 0, 13, 0]);
        rom[s + 8..s + 13].copy_from_slice(&[0x80, 0x00, 0x00, 0x00, 0x01]);
        rom[s + 13..s + 20].copy_from_slice(&[0x82, 0x00, 0x9f, 0x0f, 36, 30, 0x80]);
        rom
    }

    #[test]
    fn banked_seq_psg_discovers_and_renders_audible_wav() {
        let rom = build_synthetic_banked_seq_rom();
        let disc = discover_banked_seq_psg(&rom).expect("should discover banked_seq_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_banked_seq_psg_track_wav(&rom, &disc, 0, 1.0).expect("should render wav");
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
