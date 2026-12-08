//! Multi-segment envelope PSG+voice 4-channel sound driver.
//!
//! Architecture:
//! - 8 virtual slots (`0..4` BGM, `4..8` SFX; SFX overrides BGM per hardware
//!   channel `slot & 3`), ticked at VBlank (75 Hz, 40,704 CPU cycles).
//! - Driver code and lookup tables reside in a 64 KiB segment `drv_seg` inside
//!   a 1 MiB ROM bank (`base_1mb = driver_file_offset - (drv_seg << 4)`).
//! - Song table consists of 4-byte far pointers `(off: u16, seg: u16)` into
//!   the same 1 MiB bank; each song header is a `0xFF`-terminated list of
//!   3-byte channel descriptors `(ch: u8, seq_off: u16)`.
//! - Supports normal PSG notes (`0x00..=0x5F`) with attack/decay/sustain/release
//!   stereo envelopes, vibrato LFOs, pitch envelopes, 16-byte custom waveforms
//!   (`0xF6`), Ch4 noise drum table, and raw pitch/volume modes (`0xF0`/`0xF2`).

use crate::drivers::common::{
    find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink, DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Driver init prologue: `push ax..es; mov ax, 0; mov ds, ax; mov al, 0xf; mov [ram], al`.
const INIT_SIG: [u8; 17] = [
    0x50, 0x55, 0x53, 0x51, 0x52, 0x56, 0x57, 0x1e, 0x06, 0xb8, 0x00, 0x00, 0x8e, 0xd8, 0xb0, 0x0f,
    0xa2,
];

/// Song-table far-pointer loader: `shl bx, 2; mov si, imm16; mov di, es:[bx+si]; add bx, 2; mov ax, es:[bx+si]; mov es, ax`.
const SONG_TBL_PRE: [u8; 4] = [0xc1, 0xe3, 0x02, 0xbe];
const SONG_TBL_POST: [u8; 11] = [
    0x26, 0x8b, 0x38, 0x83, 0xc3, 0x02, 0x26, 0x8b, 0x00, 0x8e, 0xc0,
];

/// Pitch-table lookup: `mov bx, ax; shl bx, 1; mov si, imm16; mov ax, es:[bx+si]; mov ax, ax`.
const PITCH_TBL_PRE: [u8; 5] = [0x8b, 0xd8, 0xd1, 0xe3, 0xbe];
const PITCH_TBL_POST: [u8; 5] = [0x26, 0x8b, 0x00, 0x8b, 0xc0];

/// Drum-table lookup: `mov cl, al; mov di, imm16; mov bl, es:[di]; cmp bl, 0xff`.
const DRUM_TBL_PRE: [u8; 3] = [0x8a, 0xc8, 0xbf];
const DRUM_TBL_POST: [u8; 6] = [0x26, 0x8a, 0x1d, 0x80, 0xfb, 0xff];

/// Pan-table lookup: `shr al, 4; mov ah, 0; mov bx, ax; mov si, imm16; mov al, es:[bx+si]`.
const PAN_TBL_PRE: [u8; 8] = [0xc0, 0xe8, 0x04, 0xb4, 0x00, 0x8b, 0xd8, 0xbe];
const PAN_TBL_POST: [u8; 3] = [0x26, 0x8a, 0x00];

/// Indirect `u16` offset-table lookup: `shl bx, 1; mov si, imm16; mov di, es:[bx+si]`.
const ENV_TBL_PRE: [u8; 3] = [0xd1, 0xe3, 0xbe];
const ENV_TBL_POST: [u8; 3] = [0x26, 0x8b, 0x38];

const MAX_COMMANDS_PER_TICK: usize = 256;
const MAX_SONGS: usize = 512;
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX song in a voice-PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoicePsgTrack {
    pub index: usize,
    pub is_sfx: bool,
    pub seg: u16,
    pub header_offset: usize,
    /// `(slot 0..8, seq_off_within_seg)`.
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for a multi-segment envelope PSG+voice ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoicePsgDiscovery {
    pub drv_file_offset: usize,
    pub drv_seg: u16,
    pub base_1mb: usize,
    pub wave_table_off: u16,
    pub pitch_table_off: u16,
    pub attack_env_table_off: u16,
    pub decay_env_table_off: u16,
    pub pitch_env_table_off: u16,
    pub drum_table_off: u16,
    pub vib_table_offs: [u16; 4],
    pub pan_left_off: u16,
    pub pan_right_off: u16,
    pub song_table_off: u16,
    pub tracks: Vec<VoicePsgTrack>,
}

impl VoicePsgDiscovery {
    /// Convert discovered tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let mut chs: Vec<u8> = t.channels.iter().map(|&(c, _)| c & 3).collect();
            chs.sort_unstable();
            chs.dedup();
            let track_count = t.channels.len().max(1) as u16;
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

fn find_u16_between(code: &[u8], pre: &[u8], post: &[u8], start: usize) -> Option<(usize, u16)> {
    let mut pos = start;
    while pos < code.len() {
        let rel = find_subslice(&code[pos..], pre)?;
        let hit = pos + rel;
        let val_off = hit + pre.len();
        let post_off = val_off + 2;
        if post_off + post.len() <= code.len() && &code[post_off..post_off + post.len()] == post {
            let val = read_u16_le(code, val_off)?;
            return Some((hit, val));
        }
        pos = hit + 1;
    }
    None
}

fn extract_vib_tables(code: &[u8]) -> Option<(usize, [u16; 4])> {
    // Pattern: BE <t0> EB 2A BE <t1> EB 25 BE <t2> EB 20 BE <t3> EB 1B
    let len = 20usize;
    if code.len() < len {
        return None;
    }
    for i in 0..=code.len() - len {
        if code[i] == 0xbe
            && code[i + 3] == 0xeb
            && code[i + 4] == 0x2a
            && code[i + 5] == 0xbe
            && code[i + 8] == 0xeb
            && code[i + 9] == 0x25
            && code[i + 10] == 0xbe
            && code[i + 13] == 0xeb
            && code[i + 14] == 0x20
            && code[i + 15] == 0xbe
            && code[i + 18] == 0xeb
            && code[i + 19] == 0x1b
        {
            let t0 = read_u16_le(code, i + 1)?;
            let t1 = read_u16_le(code, i + 6)?;
            let t2 = read_u16_le(code, i + 11)?;
            let t3 = read_u16_le(code, i + 16)?;
            return Some((i, [t0, t1, t2, t3]));
        }
    }
    None
}

/// True when a channel stream terminates immediately without playing any note or jumping.
fn is_immediate_stop_stub(rom: &[u8], seg_base: usize, seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    let mut mode = 0u8;
    for _ in 0..24 {
        let Some(&op) = rom.get(seg_base.saturating_add(pos)) else {
            return true;
        };
        pos = pos.saturating_add(1);
        match op {
            0x00..=0x5f => return false,
            0x60..=0xcf => {
                if mode == 0 {
                    // rest/tie + 1-byte dur; keep checking
                    pos = pos.saturating_add(1);
                } else {
                    return false;
                }
            }
            0xd0..=0xdf => {}
            0xe0 => pos = pos.saturating_add(2),
            0xe1..=0xef => pos = pos.saturating_add(4),
            0xf0 => mode = 1,
            0xf1 => mode = 0,
            0xf2 => mode = 2,
            0xf3 | 0xf4 => {}
            0xf5 | 0xf6 | 0xf8 => pos = pos.saturating_add(1),
            0xf9 => pos = pos.saturating_add(2),
            0xfe => return false,
            0xf7 | 0xfa..=0xfd | 0xff => return true,
        }
    }
    false
}

/// Attempt to discover a multi-segment envelope PSG+voice sound driver in `rom`.
pub fn discover_voice_psg(rom: &[u8]) -> Result<VoicePsgDiscovery> {
    let mut search_pos = 0usize;
    while search_pos + INIT_SIG.len() + 32 <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_pos..], &INIT_SIG) else {
            break;
        };
        let drv_off = search_pos + rel;
        search_pos = drv_off + 1;

        let Some(code) = rom.get(drv_off..drv_off.saturating_add(0x1000).min(rom.len())) else {
            continue;
        };

        // Immediately after INIT_SIG (+2 bytes RAM addr): B8 <seg_lo> <seg_hi> 8E C0 B9 00 00 BF
        let seg_pos = INIT_SIG.len() + 2;
        if code.get(seg_pos) != Some(&0xb8)
            || code.get(seg_pos + 3..seg_pos + 9) != Some(&[0x8e, 0xc0, 0xb9, 0x00, 0x00, 0xbf])
        {
            continue;
        }
        let Some(drv_seg) = read_u16_le(code, seg_pos + 1) else {
            continue;
        };
        let Some(base_1mb) = drv_off.checked_sub(usize::from(drv_seg) << 4) else {
            continue;
        };

        // Wave table offset in init loop: BE <lo> <hi> BB 00 00 EB 06 26 8A 00
        let Some((_, wave_table_off)) = find_u16_between(
            code,
            &[0xbe],
            &[0xbb, 0x00, 0x00, 0xeb, 0x06, 0x26, 0x8a, 0x00],
            0,
        ) else {
            continue;
        };
        let Some((vib_pos, vib_table_offs)) = extract_vib_tables(code) else {
            continue;
        };
        let Some((pe_pos, pitch_env_table_off)) =
            find_u16_between(code, &ENV_TBL_PRE, &ENV_TBL_POST, vib_pos)
        else {
            continue;
        };
        let Some((pt_pos, pitch_table_off)) =
            find_u16_between(code, &PITCH_TBL_PRE, &PITCH_TBL_POST, pe_pos)
        else {
            continue;
        };
        let Some((dr_pos, drum_table_off)) =
            find_u16_between(code, &DRUM_TBL_PRE, &DRUM_TBL_POST, pt_pos)
        else {
            continue;
        };
        let Some((atk_pos, attack_env_table_off)) =
            find_u16_between(code, &ENV_TBL_PRE, &ENV_TBL_POST, dr_pos)
        else {
            continue;
        };
        let Some((dec_pos, decay_env_table_off)) =
            find_u16_between(code, &ENV_TBL_PRE, &ENV_TBL_POST, atk_pos + 4)
        else {
            continue;
        };
        let Some((pl_pos, pan_left_off)) =
            find_u16_between(code, &PAN_TBL_PRE, &PAN_TBL_POST, dec_pos)
        else {
            continue;
        };
        let Some((pr_pos, pan_right_off)) =
            find_u16_between(code, &PAN_TBL_PRE, &PAN_TBL_POST, pl_pos + 8)
        else {
            continue;
        };
        let Some((_, song_table_off)) =
            find_u16_between(code, &SONG_TBL_PRE, &SONG_TBL_POST, pr_pos)
        else {
            continue;
        };

        // Enumerate song table up to pitch_table_off (or invalid far pointer).
        let max_by_layout = if pitch_table_off > song_table_off {
            usize::from(pitch_table_off - song_table_off) / 4
        } else {
            MAX_SONGS
        };
        let limit = max_by_layout.min(MAX_SONGS);
        let mut tracks = Vec::new();
        for idx in 0..limit {
            let entry_off = drv_off
                .saturating_add(usize::from(song_table_off))
                .saturating_add(idx * 4);
            let Some(off) = read_u16_le(rom, entry_off) else {
                break;
            };
            let Some(seg) = read_u16_le(rom, entry_off + 2) else {
                break;
            };
            if !(0x4000..=0xfff0).contains(&seg) {
                break;
            }
            let seg_base = base_1mb.saturating_add(usize::from(seg) << 4);
            let hdr_off = seg_base.saturating_add(usize::from(off));
            if hdr_off >= rom.len() {
                break;
            }
            let mut chs = Vec::new();
            let mut q = hdr_off;
            let mut ok = true;
            for _ in 0..12 {
                let Some(&ch) = rom.get(q) else {
                    ok = false;
                    break;
                };
                if ch == 0xff {
                    break;
                }
                if ch >= 8 {
                    ok = false;
                    break;
                }
                let Some(seq_off) = read_u16_le(rom, q + 1) else {
                    ok = false;
                    break;
                };
                if seg_base.saturating_add(usize::from(seq_off)) >= rom.len() {
                    ok = false;
                    break;
                }
                chs.push((ch, seq_off));
                q = q.saturating_add(3);
            }
            if !ok {
                break;
            }
            if chs.is_empty()
                || chs
                    .iter()
                    .all(|&(_, sq)| is_immediate_stop_stub(rom, seg_base, sq))
            {
                continue;
            }
            let is_sfx = chs.iter().all(|&(c, _)| c >= 4);
            tracks.push(VoicePsgTrack {
                index: idx,
                is_sfx,
                seg,
                header_offset: hdr_off,
                channels: chs,
            });
        }

        if !tracks.is_empty() {
            return Ok(VoicePsgDiscovery {
                drv_file_offset: drv_off,
                drv_seg,
                base_1mb,
                wave_table_off,
                pitch_table_off,
                attack_env_table_off,
                decay_env_table_off,
                pitch_env_table_off,
                drum_table_off,
                vib_table_offs,
                pan_left_off,
                pan_right_off,
                song_table_off,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no multi-segment envelope PSG+voice driver found".into(),
    ))
}

#[derive(Clone)]
struct SlotState {
    active: bool,
    seg_base: usize,
    seq_off: u16,
    timer: u8,
    mode: u8,
    ch_vol: u8,
    pan_idx: u8,
    wave_idx: u8,
    noise_flag: u8,
    base_period: u16,
    l_atk_idx: u8,
    l_dec_idx: u8,
    r_atk_idx: u8,
    r_dec_idx: u8,
    l_env_stage: u8,
    l_env_pos: u8,
    l_env_val: u8,
    r_env_stage: u8,
    r_env_pos: u8,
    r_env_val: u8,
    out_vol_byte: u8,
    vib_type: u8,
    vib_shift: u8,
    vib_delay_init: u8,
    vib_delay: u8,
    vib_pos: u8,
    pitch_env_idx: u8,
    pitch_env_done: bool,
    pitch_env_pos: u8,
    pitch_env_last: i16,
}

impl SlotState {
    fn new() -> Self {
        Self {
            active: false,
            seg_base: 0,
            seq_off: 0,
            timer: 0,
            mode: 0,
            ch_vol: 0x0f,
            pan_idx: 0,
            wave_idx: 0,
            noise_flag: 0,
            base_period: 0,
            l_atk_idx: 0,
            l_dec_idx: 0,
            r_atk_idx: 0,
            r_dec_idx: 0,
            l_env_stage: 0,
            l_env_pos: 0,
            l_env_val: 0,
            r_env_stage: 0,
            r_env_pos: 0,
            r_env_val: 0,
            out_vol_byte: 0,
            vib_type: 0,
            vib_shift: 7,
            vib_delay_init: 0,
            vib_delay: 0,
            vib_pos: 0,
            pitch_env_idx: 0,
            pitch_env_done: false,
            pitch_env_pos: 0,
            pitch_env_last: 0,
        }
    }

    fn fetch_u8(&mut self, rom: &[u8]) -> Option<u8> {
        let b = *rom.get(self.seg_base.saturating_add(usize::from(self.seq_off)))?;
        self.seq_off = self.seq_off.wrapping_add(1);
        Some(b)
    }
}

fn read_drv_u8(rom: &[u8], disc: &VoicePsgDiscovery, off: u16) -> Option<u8> {
    rom.get(disc.drv_file_offset.saturating_add(usize::from(off)))
        .copied()
}

fn read_drv_u16(rom: &[u8], disc: &VoicePsgDiscovery, off: u16) -> Option<u16> {
    read_u16_le(rom, disc.drv_file_offset.saturating_add(usize::from(off)))
}

fn apply_left_vol(rom: &[u8], disc: &VoicePsgDiscovery, st: &mut SlotState, raw: u8) {
    let pan_gain = read_drv_u8(
        rom,
        disc,
        disc.pan_left_off.wrapping_add(u16::from(st.pan_idx & 7)),
    )
    .unwrap_or(0x10);
    let scaled = ((u16::from(raw) * u16::from(pan_gain)) >> 4).min(0x0f) as u8;
    st.out_vol_byte = (scaled << 4) | (st.out_vol_byte & 0x0f);
}

fn apply_right_vol(rom: &[u8], disc: &VoicePsgDiscovery, st: &mut SlotState, raw: u8) {
    let pan_gain = read_drv_u8(
        rom,
        disc,
        disc.pan_right_off.wrapping_add(u16::from(st.pan_idx & 7)),
    )
    .unwrap_or(0x10);
    let scaled = ((u16::from(raw) * u16::from(pan_gain)) >> 4).min(0x0f) as u8;
    st.out_vol_byte = (st.out_vol_byte & 0xf0) | (scaled & 0x0f);
}

fn step_envelope(rom: &[u8], disc: &VoicePsgDiscovery, st: &mut SlotState) {
    // Left channel envelope
    if st.l_env_stage == 0 {
        let ptr_off = disc
            .attack_env_table_off
            .wrapping_add(u16::from(st.l_atk_idx) * 2);
        let env_base = read_drv_u16(rom, disc, ptr_off).unwrap_or(0);
        let val =
            read_drv_u8(rom, disc, env_base.wrapping_add(u16::from(st.l_env_pos))).unwrap_or(0xff);
        if val == 0xff {
            st.l_env_pos = 0;
            st.l_env_stage = 1;
        } else {
            let v = (((u16::from(val.wrapping_add(1)) * u16::from(st.ch_vol)) & 0xff) >> 4) as u8;
            apply_left_vol(rom, disc, st, v);
            st.l_env_val = v;
            st.l_env_pos = st.l_env_pos.wrapping_add(1);
        }
    }
    if st.l_env_stage == 1 {
        let ptr_off = disc
            .decay_env_table_off
            .wrapping_add(u16::from(st.l_dec_idx) * 2);
        let env_base = read_drv_u16(rom, disc, ptr_off).unwrap_or(0);
        let val =
            read_drv_u8(rom, disc, env_base.wrapping_add(u16::from(st.l_env_pos))).unwrap_or(0xff);
        if val == 0xff {
            st.l_env_pos = 0;
            st.l_env_stage = 2;
        } else {
            let v = (((u16::from(val.wrapping_add(1)) * u16::from(st.ch_vol & 0x0f)) & 0xff) >> 4)
                as u8;
            apply_left_vol(rom, disc, st, v);
            st.l_env_val = v;
            st.l_env_pos = st.l_env_pos.wrapping_add(1);
        }
    }
    if st.l_env_stage == 2 {
        let v = st.l_env_val;
        apply_left_vol(rom, disc, st, v);
    } else if st.l_env_stage > 2 {
        st.l_env_val = st.l_env_val.saturating_sub(1);
        let v = st.l_env_val;
        apply_left_vol(rom, disc, st, v);
    }

    // Right channel envelope
    if st.r_env_stage == 0 {
        let ptr_off = disc
            .attack_env_table_off
            .wrapping_add(u16::from(st.r_atk_idx) * 2);
        let env_base = read_drv_u16(rom, disc, ptr_off).unwrap_or(0);
        let val =
            read_drv_u8(rom, disc, env_base.wrapping_add(u16::from(st.r_env_pos))).unwrap_or(0xff);
        if val == 0xff {
            st.r_env_pos = 0;
            st.r_env_stage = 1;
        } else {
            let v = (((u16::from(val.wrapping_add(1)) * u16::from(st.ch_vol)) & 0xff) >> 4) as u8;
            apply_right_vol(rom, disc, st, v);
            st.r_env_val = v;
            st.r_env_pos = st.r_env_pos.wrapping_add(1);
        }
    }
    if st.r_env_stage == 1 {
        let ptr_off = disc
            .decay_env_table_off
            .wrapping_add(u16::from(st.r_dec_idx) * 2);
        let env_base = read_drv_u16(rom, disc, ptr_off).unwrap_or(0);
        let val =
            read_drv_u8(rom, disc, env_base.wrapping_add(u16::from(st.r_env_pos))).unwrap_or(0xff);
        if val == 0xff {
            st.r_env_pos = 0;
            st.r_env_stage = 2;
        } else {
            let v = (((u16::from(val.wrapping_add(1)) * u16::from(st.ch_vol & 0x0f)) & 0xff) >> 4)
                as u8;
            apply_right_vol(rom, disc, st, v);
            st.r_env_val = v;
            st.r_env_pos = st.r_env_pos.wrapping_add(1);
        }
    }
    if st.r_env_stage == 2 {
        let v = st.r_env_val;
        apply_right_vol(rom, disc, st, v);
    } else if st.r_env_stage > 2 {
        st.r_env_val = st.r_env_val.saturating_sub(1);
        let v = st.r_env_val;
        apply_right_vol(rom, disc, st, v);
    }
}

/// Synthesize one discovered track from a voice-PSG ROM to a 16-bit stereo 24 kHz WAV buffer.
pub fn render_voice_psg_track_wav(
    rom: &[u8],
    disc: &VoicePsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let max_ticks = vblank_max_ticks(max_seconds);

    let mut slots: [SlotState; 8] = std::array::from_fn(|_| SlotState::new());
    let seg_base = disc.base_1mb.saturating_add(usize::from(track.seg) << 4);
    for &(ch, seq_off) in &track.channels {
        if usize::from(ch) < 8 {
            let st = &mut slots[usize::from(ch)];
            st.active = true;
            st.seg_base = seg_base;
            st.seq_off = seq_off;
        }
    }

    let mut sink = PsgEventSink::new();
    // Initialize wave RAM from driver's default waveform 0.
    let w0_off = disc
        .drv_file_offset
        .saturating_add(usize::from(disc.wave_table_off));
    let default_wave: [u8; 16] = rom
        .get(w0_off..w0_off.saturating_add(16))
        .and_then(|s| s.try_into().ok())
        .unwrap_or(DEFAULT_SQUARE_WAVE);
    for ch in 0..4u8 {
        sink.load_wave(0, ch, &default_wave);
    }
    sink.push_waves(0);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x90, 0x0f);

    let mut loaded_wave = [0xffu8; 4];
    let mut noise_trigger = [0u8; 2];
    let mut noise_tap = [0u8; 2];
    let mut snd_ctrl = 0x0fu8;
    let mut master_ctrl = 0x0fu8;
    let mut skip_cnt = 0x4bu8;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        if skip_cnt == 0 {
            skip_cnt = 0x4b;
            continue;
        }
        skip_cnt -= 1;

        for ch in 0..8usize {
            if !slots[ch].active {
                continue;
            }
            if slots[ch].timer == 0 {
                let mut ops = 0usize;
                while ops < MAX_COMMANDS_PER_TICK && slots[ch].active {
                    ops += 1;
                    let Some(op) = slots[ch].fetch_u8(rom) else {
                        slots[ch].active = false;
                        break;
                    };
                    if op < 0xd0 {
                        let st = &mut slots[ch];
                        if st.mode == 1 {
                            let Some(b1) = st.fetch_u8(rom) else {
                                st.active = false;
                                break;
                            };
                            let v = b1 & 0x0f;
                            apply_left_vol(rom, disc, st, v);
                            apply_right_vol(rom, disc, st, v);
                            st.base_period = ((u16::from(op) << 8) | u16::from(b1)) >> 4;
                            st.pitch_env_done = false;
                            st.pitch_env_pos = 0;
                        } else if st.mode == 2 {
                            let (Some(b1), Some(b2)) = (st.fetch_u8(rom), st.fetch_u8(rom)) else {
                                st.active = false;
                                break;
                            };
                            st.base_period = (u16::from(op & 7) << 8) | u16::from(b1);
                            apply_left_vol(rom, disc, st, b2 >> 4);
                            apply_right_vol(rom, disc, st, b2 & 0x0f);
                            st.pitch_env_done = false;
                            st.pitch_env_pos = 0;
                        } else if op < 0x60 {
                            let mut note = op;
                            let mut play_note = true;
                            if (ch == 3 || ch == 7) && st.noise_flag != 0 {
                                // Drum table lookup (7-byte records terminated by 0xff)
                                let mut di = disc.drum_table_off;
                                let mut found = false;
                                for _ in 0..64 {
                                    let Some(tag) = read_drv_u8(rom, disc, di) else {
                                        break;
                                    };
                                    if tag == 0xff {
                                        break;
                                    }
                                    if tag == op {
                                        st.l_atk_idx =
                                            read_drv_u8(rom, disc, di.wrapping_add(1)).unwrap_or(0);
                                        st.l_dec_idx =
                                            read_drv_u8(rom, disc, di.wrapping_add(2)).unwrap_or(0);
                                        st.r_atk_idx =
                                            read_drv_u8(rom, disc, di.wrapping_add(3)).unwrap_or(0);
                                        st.r_dec_idx =
                                            read_drv_u8(rom, disc, di.wrapping_add(4)).unwrap_or(0);
                                        let grp = ch >> 2;
                                        noise_tap[grp] =
                                            read_drv_u8(rom, disc, di.wrapping_add(5)).unwrap_or(0);
                                        noise_trigger[grp] = 0x18;
                                        note =
                                            read_drv_u8(rom, disc, di.wrapping_add(6)).unwrap_or(0);
                                        found = true;
                                        break;
                                    }
                                    di = di.wrapping_add(7);
                                }
                                if !found {
                                    play_note = false;
                                }
                            }
                            if play_note {
                                let p_off = disc.pitch_table_off.wrapping_add(u16::from(note) * 2);
                                st.base_period = read_drv_u16(rom, disc, p_off).unwrap_or(0);
                                st.vib_pos = 0;
                                st.vib_delay = st.vib_delay_init;
                                st.pitch_env_done = false;
                                st.pitch_env_pos = 0;
                                st.l_env_stage = 0;
                                st.l_env_pos = 0;
                                st.r_env_stage = 0;
                                st.r_env_pos = 0;
                                step_envelope(rom, disc, st);
                            }
                        } else if op == 0x60 {
                            st.l_env_stage = 3;
                            st.r_env_stage = 3;
                            step_envelope(rom, disc, st);
                        } else if op == 0x61 {
                            step_envelope(rom, disc, st);
                        }
                        let dur = st.fetch_u8(rom).unwrap_or(1);
                        st.timer = dur.saturating_sub(1);
                        break;
                    } else if op < 0xe0 {
                        slots[ch].ch_vol = op & 0x0f;
                    } else if op < 0xf0 {
                        if (op & 0x0f) == 0 {
                            let (Some(a), Some(d)) =
                                (slots[ch].fetch_u8(rom), slots[ch].fetch_u8(rom))
                            else {
                                slots[ch].active = false;
                                break;
                            };
                            slots[ch].l_atk_idx = a;
                            slots[ch].r_atk_idx = a;
                            slots[ch].l_dec_idx = d;
                            slots[ch].r_dec_idx = d;
                        } else {
                            let (Some(la), Some(ld), Some(ra), Some(rd)) = (
                                slots[ch].fetch_u8(rom),
                                slots[ch].fetch_u8(rom),
                                slots[ch].fetch_u8(rom),
                                slots[ch].fetch_u8(rom),
                            ) else {
                                slots[ch].active = false;
                                break;
                            };
                            slots[ch].l_atk_idx = la;
                            slots[ch].l_dec_idx = ld;
                            slots[ch].r_atk_idx = ra;
                            slots[ch].r_dec_idx = rd;
                        }
                    } else {
                        match op {
                            0xf0 => slots[ch].mode = 1,
                            0xf1 => slots[ch].mode = 0,
                            0xf2 => slots[ch].mode = 2,
                            0xf3 => {}
                            0xf4 => master_ctrl &= 0x09,
                            0xf5 => {
                                let _ = slots[ch].fetch_u8(rom);
                            }
                            0xf6 => {
                                let Some(w) = slots[ch].fetch_u8(rom) else {
                                    slots[ch].active = false;
                                    break;
                                };
                                slots[ch].wave_idx = w;
                                if ch == 3 || ch == 7 {
                                    if w < 0x80 {
                                        slots[ch].noise_flag = 0;
                                    } else {
                                        slots[ch].noise_flag = 0x80;
                                        if slots[ch].mode != 0 {
                                            let grp = ch >> 2;
                                            noise_tap[grp] = 0;
                                            noise_trigger[grp] = 0x18;
                                        }
                                    }
                                }
                            }
                            0xf8 => {
                                let Some(idx) = slots[ch].fetch_u8(rom) else {
                                    slots[ch].active = false;
                                    break;
                                };
                                slots[ch].pitch_env_idx = idx;
                            }
                            0xf9 => {
                                let (Some(b1), Some(b2)) =
                                    (slots[ch].fetch_u8(rom), slots[ch].fetch_u8(rom))
                                else {
                                    slots[ch].active = false;
                                    break;
                                };
                                slots[ch].vib_type = b1 & 0x30;
                                slots[ch].vib_shift = 7u8.saturating_sub(b1 & 7);
                                slots[ch].vib_delay_init = b2;
                            }
                            0xfe => {
                                let (Some(lo), Some(hi)) =
                                    (slots[ch].fetch_u8(rom), slots[ch].fetch_u8(rom))
                                else {
                                    slots[ch].active = false;
                                    break;
                                };
                                slots[ch].seq_off = u16::from_le_bytes([lo, hi]);
                            }
                            _ => {
                                slots[ch].out_vol_byte = 0;
                                slots[ch].active = false;
                                break;
                            }
                        }
                    }
                }
            } else {
                slots[ch].timer = slots[ch].timer.saturating_sub(1);
                if slots[ch].mode == 0 {
                    step_envelope(rom, disc, &mut slots[ch]);
                }
            }

            // Compute vibrato delta
            let vib_delta: i16 = if slots[ch].vib_delay == 0 {
                let tbl_idx = match slots[ch].vib_type {
                    0x00 => 0,
                    0x10 => 1,
                    0x20 => 2,
                    _ => 3,
                };
                let tbl_base = disc.vib_table_offs[tbl_idx];
                let mut v = read_drv_u16(
                    rom,
                    disc,
                    tbl_base.wrapping_add(u16::from(slots[ch].vib_pos)),
                )
                .unwrap_or(0);
                if v == 3 {
                    slots[ch].vib_pos = 0;
                    v = read_drv_u16(rom, disc, tbl_base).unwrap_or(0);
                }
                slots[ch].vib_pos = slots[ch].vib_pos.wrapping_add(2);
                if slots[ch].vib_shift >= 7 {
                    0
                } else {
                    (v as i16) >> slots[ch].vib_shift
                }
            } else {
                slots[ch].vib_delay = slots[ch].vib_delay.saturating_sub(1);
                0
            };

            let mut period = slots[ch].base_period.wrapping_add(vib_delta as u16);

            // Pitch envelope delta
            if !slots[ch].pitch_env_done {
                let pe_ptr = disc
                    .pitch_env_table_off
                    .wrapping_add(u16::from(slots[ch].pitch_env_idx) * 2);
                let pe_base = read_drv_u16(rom, disc, pe_ptr).unwrap_or(0);
                let raw = read_drv_u16(
                    rom,
                    disc,
                    pe_base.wrapping_add(u16::from(slots[ch].pitch_env_pos) * 2),
                )
                .unwrap_or(0x7fff);
                if raw == 0x7fff {
                    slots[ch].pitch_env_done = true;
                } else {
                    let d = raw as i16;
                    period = period.wrapping_add(d as u16);
                    slots[ch].pitch_env_last = d;
                    slots[ch].pitch_env_pos = slots[ch].pitch_env_pos.wrapping_add(1);
                }
            } else {
                period = period.wrapping_add(slots[ch].pitch_env_last as u16);
            }

            // Skip hardware output if BGM slot is overridden by active SFX slot on same HW ch
            if ch < 4 && slots[ch + 4].active {
                continue;
            }
            let hw = (ch & 3) as u8;
            let w_idx = slots[ch].wave_idx;
            if w_idx < 0x80 && loaded_wave[usize::from(hw)] != w_idx {
                loaded_wave[usize::from(hw)] = w_idx;
                let w_off = disc
                    .drv_file_offset
                    .saturating_add(usize::from(disc.wave_table_off))
                    .saturating_add(usize::from(w_idx) << 4);
                if let Some(wb) = rom.get(w_off..w_off.saturating_add(16)) {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(wb);
                    sink.load_wave(cycle, hw, &arr);
                }
            }
            sink.write_pitch(cycle, hw, period);
            sink.write_port(cycle, 0x88 + hw, slots[ch].out_vol_byte);

            if hw == 3 {
                let new_ctrl = (snd_ctrl & 0x7f) | slots[ch].noise_flag;
                if new_ctrl != snd_ctrl {
                    snd_ctrl = new_ctrl;
                    sink.write_port(cycle, 0x90, snd_ctrl);
                }
                let grp = ch >> 2;
                if noise_trigger[grp] != 0 {
                    sink.write_port(cycle, 0x8e, noise_trigger[grp] | noise_tap[grp]);
                    noise_trigger[grp] = 0;
                }
            }
        }

        if master_ctrl != 0x0f {
            sink.write_port(cycle, 0x91, master_ctrl);
        }

        if !slots.iter().any(|s| s.active) {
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

    fn build_synthetic_voice_psg_rom() -> Vec<u8> {
        // 512 KiB ROM: drv_seg = 0x8000 at file offset 0x00000 (base_1mb = 0 -> drv_off = 0x80000?
        // Use 1 MiB ROM with drv_seg = 0x6000 at drv_off = 0x60000 so base_1mb = 0).
        let mut rom = vec![0u8; 0x100000];
        let drv = 0x60000usize;
        let mut c = drv;
        // 1. INIT_SIG + RAM addr + B8 00 60 8E C0 B9 00 00 BF
        rom[c..c + INIT_SIG.len()].copy_from_slice(&INIT_SIG);
        c += INIT_SIG.len();
        rom[c..c + 2].copy_from_slice(&[0x76, 0x0d]);
        c += 2;
        rom[c..c + 9].copy_from_slice(&[0xb8, 0x00, 0x60, 0x8e, 0xc0, 0xb9, 0x00, 0x00, 0xbf]);
        c += 9;
        // 2. Wave table @ 0x1200
        rom[c..c + 11].copy_from_slice(&[
            0xbe, 0x00, 0x12, 0xbb, 0x00, 0x00, 0xeb, 0x06, 0x26, 0x8a, 0x00,
        ]);
        c += 11;
        // 3. Vib tables @ 0x1400..0x1406
        rom[c..c + 20].copy_from_slice(&[
            0xbe, 0x00, 0x14, 0xeb, 0x2a, 0xbe, 0x02, 0x14, 0xeb, 0x25, 0xbe, 0x04, 0x14, 0xeb,
            0x20, 0xbe, 0x06, 0x14, 0xeb, 0x1b,
        ]);
        c += 20;
        // 4. Pitch env table @ 0x1410
        rom[c..c + 8].copy_from_slice(&[0xd1, 0xe3, 0xbe, 0x10, 0x14, 0x26, 0x8b, 0x38]);
        c += 8;
        // 5. Pitch table @ 0x1100
        rom[c..c + 12].copy_from_slice(&[
            0x8b, 0xd8, 0xd1, 0xe3, 0xbe, 0x00, 0x11, 0x26, 0x8b, 0x00, 0x8b, 0xc0,
        ]);
        c += 12;
        // 6. Drum table @ 0x1420
        rom[c..c + 11].copy_from_slice(&[
            0x8a, 0xc8, 0xbf, 0x20, 0x14, 0x26, 0x8a, 0x1d, 0x80, 0xfb, 0xff,
        ]);
        c += 11;
        // 7. Attack env table @ 0x1300, Decay env table @ 0x1310
        rom[c..c + 8].copy_from_slice(&[0xd1, 0xe3, 0xbe, 0x00, 0x13, 0x26, 0x8b, 0x38]);
        c += 8;
        rom[c..c + 8].copy_from_slice(&[0xd1, 0xe3, 0xbe, 0x10, 0x13, 0x26, 0x8b, 0x38]);
        c += 8;
        // 8. Pan left @ 0x1000, Pan right @ 0x1008
        rom[c..c + 13].copy_from_slice(&[
            0xc0, 0xe8, 0x04, 0xb4, 0x00, 0x8b, 0xd8, 0xbe, 0x00, 0x10, 0x26, 0x8a, 0x00,
        ]);
        c += 13;
        rom[c..c + 13].copy_from_slice(&[
            0xc0, 0xe8, 0x04, 0xb4, 0x00, 0x8b, 0xd8, 0xbe, 0x08, 0x10, 0x26, 0x8a, 0x00,
        ]);
        c += 13;
        // 9. Song table @ 0x1020
        rom[c..c + 17].copy_from_slice(&[
            0xc1, 0xe3, 0x02, 0xbe, 0x20, 0x10, 0x26, 0x8b, 0x38, 0x83, 0xc3, 0x02, 0x26, 0x8b,
            0x00, 0x8e, 0xc0,
        ]);

        // Populate tables
        rom[drv + 0x1000..drv + 0x1010].fill(0x10); // pan L/R
        rom[drv + 0x1020..drv + 0x1024].copy_from_slice(&[0x00, 0x00, 0x00, 0x70]); // song 0 @ 0x7000:0x0000
        rom[drv + 0x1100 + 24 * 2..drv + 0x1100 + 25 * 2].copy_from_slice(&0x0600u16.to_le_bytes());
        rom[drv + 0x1200..drv + 0x1210].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        // Attack env 0 -> 0x1320: [0x0f, 0xff]
        rom[drv + 0x1300..drv + 0x1302].copy_from_slice(&0x1320u16.to_le_bytes());
        rom[drv + 0x1320..drv + 0x1322].copy_from_slice(&[0x0f, 0xff]);
        // Decay env 0 -> 0x1322: [0x0c, 0xff]
        rom[drv + 0x1310..drv + 0x1312].copy_from_slice(&0x1322u16.to_le_bytes());
        rom[drv + 0x1322..drv + 0x1324].copy_from_slice(&[0x0c, 0xff]);
        // Vib tables: 0x0003 sentinel
        for k in 0..4 {
            rom[drv + 0x1400 + k * 2..drv + 0x1402 + k * 2].copy_from_slice(&3u16.to_le_bytes());
        }
        // Pitch env 0 -> 0x1418: [0x7fff]
        rom[drv + 0x1410..drv + 0x1412].copy_from_slice(&0x1418u16.to_le_bytes());
        rom[drv + 0x1418..drv + 0x141a].copy_from_slice(&0x7fffu16.to_le_bytes());
        rom[drv + 0x1420] = 0xff; // empty drum table

        // Song 0 at 0x7000:0x0000 (file 0x70000)
        let s = 0x70000usize;
        rom[s..s + 4].copy_from_slice(&[0x00, 0x04, 0x00, 0xff]); // ch0 @ 0x0004
        rom[s + 4..s + 13].copy_from_slice(&[0xdf, 0xe0, 0x00, 0x00, 0xf6, 0x00, 24, 30, 0xff]);
        rom
    }

    #[test]
    fn voice_psg_discovers_and_renders_audible_wav() {
        let rom = build_synthetic_voice_psg_rom();
        let disc = discover_voice_psg(&rom).expect("should discover voice_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_voice_psg_track_wav(&rom, &disc, 0, 1.0).expect("should render wav");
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
