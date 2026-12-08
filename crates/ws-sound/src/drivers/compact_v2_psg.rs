//! Compact jump-table 4-channel PSG sound driver (`sub al, 0xD0` dispatch).
//!
//! Architecture:
//! - 8 virtual slots (4 BGM + 4 SFX) mapped onto WonderSwan PSG channels 1-4,
//!   ticked at VBlank (75 Hz, 40,704 CPU cycles).
//! - Single-byte note (`0x00..0x7E`) + duration (`u8`), rest (`0x7F`) + duration,
//!   tie suffix (`0xF8`), and `0xD0..0xFF` control opcodes dispatched via a
//!   CS-relative jump table.
//! - Supports two song-table header layouts:
//!   - **Tagged channel list**: `u16` offset table relative to table base; each
//!     song header lists `(channel_tag: 1..=8, rel_off: u16)` terminated by `0`.
//!   - **Fixed 4-channel header**: `u16` offset table relative to table base;
//!     each song header contains 4 × `(active: u8, rel_off: u16)` records.
//! - Pure 4-channel WonderSwan PSG + channel-4 LFSR noise (no Sound DMA).

use crate::drivers::common::{
    linear_seg_to_file_offset, read_u16_le, render_events_to_wav, vblank_max_ticks,
    DEFAULT_SQUARE_WAVE, PREVIEW_MAX_EVENTS,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use crate::render::{Action, CycleEvent};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// Opcode dispatch signature:
/// `sub al, 0xd0; mov bl, al; xor bh, bh; add bx, bx; mov ax, cs:[bx + jt_cs]`.
const SUB_D0_SIG: [u8; 11] = [
    0x2c, 0xd0, 0x8a, 0xd8, 0x32, 0xff, 0x03, 0xdb, 0x2e, 0x8b, 0x87,
];

/// Maximum non-blocking opcodes executed per channel per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Silence tail in VBlank ticks appended after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered BGM or SFX track in a compact jump-table PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactV2Track {
    pub index: usize,
    pub is_sfx: bool,
    pub header_offset: usize,
    /// Active `(hw_ch 0..3, stream_offset_within_stream_base)`.
    pub channels: Vec<(u8, u16)>,
}

/// Complete discovery result for a compact jump-table PSG ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactV2Discovery {
    pub cs_base: usize,
    pub stream_base: usize,
    pub pitch_tbl_cs: u16,
    pub wave_tbl_cs: u16,
    pub env_tbl_cs: u16,
    pub lfo_tbl_cs: u16,
    pub pan_tbl_cs: Option<u16>,
    pub tracks: Vec<CompactV2Track>,
}

impl CompactV2Discovery {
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

fn read_cs_u8(rom: &[u8], base: usize, off: u16) -> Option<u8> {
    rom.get(base.checked_add(usize::from(off))?).copied()
}

fn read_cs_u16(rom: &[u8], base: usize, off: u16) -> Option<u16> {
    read_u16_le(rom, base.checked_add(usize::from(off))?)
}

fn find_cs_bx_imm16(rom: &[u8], cs_base: usize, fn_cs: u16) -> Option<u16> {
    let start = cs_base.checked_add(usize::from(fn_cs))?;
    let slice = rom.get(start..start.saturating_add(36).min(rom.len()))?;
    for k in 0..slice.len().saturating_sub(5) {
        if slice[k] == 0x2e
            && (slice[k + 1] == 0x8b || slice[k + 1] == 0x8a)
            && slice[k + 2] == 0x87
        {
            return Some(u16::from_le_bytes([slice[k + 3], slice[k + 4]]));
        }
    }
    None
}

/// Auto-detect a compact jump-table PSG sound driver and enumerate its tracks.
pub fn discover_compact_v2_psg(rom: &[u8]) -> Result<CompactV2Discovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for compact jump-table PSG driver".into(),
        ));
    }

    let mut scan = 0usize;
    let mut last_err: Option<Error> = None;
    while scan + SUB_D0_SIG.len() <= rom.len() {
        let Some(rel) = rom[scan..]
            .windows(SUB_D0_SIG.len())
            .position(|w| w == SUB_D0_SIG)
        else {
            break;
        };
        let d0_off = scan + rel;
        match discover_compact_v2_psg_at(rom, d0_off) {
            Ok(disc) => return Ok(disc),
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
        scan = d0_off + 1;
    }

    Err(last_err
        .unwrap_or_else(|| Error::Malformed("compact jump-table PSG signature not found".into())))
}

fn discover_compact_v2_psg_at(rom: &[u8], d0_off: usize) -> Result<CompactV2Discovery> {
    if d0_off + 15 > rom.len() || rom[d0_off + 13] != 0xff || rom[d0_off + 14] != 0xe0 {
        return Err(Error::Malformed(
            "compact jump-table PSG jmp ax not found".into(),
        ));
    }

    let jt_cs = read_u16_le(rom, d0_off + 11)
        .ok_or_else(|| Error::Malformed("jump table offset truncated".into()))?;
    let cs_base = (d0_off + 15)
        .checked_sub(usize::from(jt_cs))
        .ok_or_else(|| Error::Malformed("invalid CS base for compact jump-table PSG".into()))?;
    let jt_rom = cs_base + usize::from(jt_cs);

    let op_f1 = read_u16_le(rom, jt_rom + (0xf1 - 0xd0) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;
    let op_f2 = read_u16_le(rom, jt_rom + (0xf2 - 0xd0) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;
    let op_f4 = read_u16_le(rom, jt_rom + (0xf4 - 0xd0) * 2)
        .ok_or_else(|| Error::Malformed("jump table truncated".into()))?;

    let env_tbl_cs = find_cs_bx_imm16(rom, cs_base, op_f1)
        .ok_or_else(|| Error::Malformed("envelope table reference not found".into()))?;
    let lfo_tbl_cs = find_cs_bx_imm16(rom, cs_base, op_f2)
        .ok_or_else(|| Error::Malformed("LFO table reference not found".into()))?;
    let pan_tbl_cs = find_cs_bx_imm16(rom, cs_base, op_f4);

    // Pitch table: `shl bx, 1; mov ax, cs:[bx + PITCH]` (`d1 e3 2e 8b 87 <lo> <hi>`)
    let p_start = d0_off.saturating_sub(0x250);
    let p_end = (d0_off + 0x420).min(rom.len());
    let pitch_tbl_cs = rom[p_start..p_end]
        .windows(7)
        .find(|w| w[..5] == [0xd1, 0xe3, 0x2e, 0x8b, 0x87])
        .map(|w| u16::from_le_bytes([w[5], w[6]]))
        .ok_or_else(|| Error::Malformed("pitch table reference not found".into()))?;

    // Wave table: `shl bx, 1; lea si, [WAVE]` (`d1 e3 8d 36 <lo> <hi>`)
    let w_end = (d0_off + 0x560).min(rom.len());
    let wave_tbl_cs = rom[d0_off..w_end]
        .windows(6)
        .find(|w| w[..4] == [0xd1, 0xe3, 0x8d, 0x36])
        .map(|w| u16::from_le_bytes([w[4], w[5]]))
        .ok_or_else(|| Error::Malformed("wave table reference not found".into()))?;

    // Try Variant A (tagged channel list): `mov si, cs:[bx + SONG_TBL]; add si, SONG_TBL`
    let a_start = d0_off.saturating_sub(0x500);
    let a_end = (d0_off + 0x300).min(rom.len());
    if let Some(song_tbl_cs) = rom[a_start..a_end].windows(9).find_map(|w| {
        if w[..3] == [0x2e, 0x8b, 0xb7] && w[5..7] == [0x81, 0xc6] && w[3..5] == w[7..9] {
            Some(u16::from_le_bytes([w[3], w[4]]))
        } else {
            None
        }
    }) {
        let tracks = parse_variant_a_tracks(rom, cs_base, song_tbl_cs);
        if !tracks.is_empty() {
            return Ok(CompactV2Discovery {
                cs_base,
                stream_base: cs_base,
                pitch_tbl_cs,
                wave_tbl_cs,
                env_tbl_cs,
                lfo_tbl_cs,
                pan_tbl_cs,
                tracks,
            });
        }
    }

    // Try Variant B (fixed 4x3-byte channel headers): `add ax, ax; mov bx, ax` (`03 c0 8b d8`)
    let b_start = (d0_off + 0x100).min(rom.len());
    let b_end = (d0_off + 0x420).min(rom.len());
    if let Some(rel) = rom[b_start..b_end]
        .windows(4)
        .position(|w| w == [0x03, 0xc0, 0x8b, 0xd8])
    {
        let after = b_start + rel + 4;
        if let Some((stream_base, tbl_off)) = resolve_variant_b_table(rom, cs_base, after) {
            let tracks = parse_variant_b_tracks(rom, stream_base, tbl_off);
            if !tracks.is_empty() {
                return Ok(CompactV2Discovery {
                    cs_base,
                    stream_base,
                    pitch_tbl_cs,
                    wave_tbl_cs,
                    env_tbl_cs,
                    lfo_tbl_cs,
                    pan_tbl_cs,
                    tracks,
                });
            }
        }
    }

    Err(Error::Malformed(
        "compact jump-table PSG song table not found".into(),
    ))
}

fn parse_variant_a_tracks(rom: &[u8], cs_base: usize, song_tbl_cs: u16) -> Vec<CompactV2Track> {
    let Some(e0) = read_cs_u16(rom, cs_base, song_tbl_cs) else {
        return Vec::new();
    };
    if e0 < 4 || !e0.is_multiple_of(2) || e0 > 512 {
        return Vec::new();
    }
    let count = usize::from(e0 / 2);
    let mut bgm = Vec::new();
    let mut sfx = Vec::new();
    for i in 0..count {
        let Some(rel_hdr) = read_cs_u16(rom, cs_base, song_tbl_cs.wrapping_add((i * 2) as u16))
        else {
            continue;
        };
        let hdr_cs = song_tbl_cs.wrapping_add(rel_hdr);
        let mut cursor = hdr_cs;
        let mut channels = Vec::new();
        let mut is_sfx = false;
        let mut valid = true;
        for _ in 0..8 {
            let Some(tag) = read_cs_u8(rom, cs_base, cursor) else {
                valid = false;
                break;
            };
            cursor = cursor.wrapping_add(1);
            if tag == 0 {
                break;
            }
            if tag > 8 {
                valid = false;
                break;
            }
            let Some(rel_stream) = read_cs_u16(rom, cs_base, cursor) else {
                valid = false;
                break;
            };
            cursor = cursor.wrapping_add(2);
            let stream_cs = cursor.wrapping_add(rel_stream);
            if cs_base
                .checked_add(usize::from(stream_cs))
                .is_none_or(|p| p >= rom.len())
            {
                valid = false;
                break;
            }
            if tag >= 5 {
                is_sfx = true;
            }
            channels.push(((tag - 1) & 3, stream_cs));
        }
        if !valid || channels.is_empty() {
            continue;
        }
        // Skip trivial silent placeholder tracks (all channels start immediately with 0xFF)
        let all_empty = channels
            .iter()
            .all(|&(_, s)| read_cs_u8(rom, cs_base, s) == Some(0xff));
        if all_empty {
            continue;
        }
        let track = CompactV2Track {
            index: i,
            is_sfx,
            header_offset: cs_base + usize::from(hdr_cs),
            channels,
        };
        if is_sfx {
            sfx.push(track);
        } else {
            bgm.push(track);
        }
    }
    bgm.extend(sfx);
    bgm
}

fn resolve_variant_b_table(rom: &[u8], cs_base: usize, after: usize) -> Option<(usize, u16)> {
    let bytes = rom.get(after..after.saturating_add(16).min(rom.len()))?;
    // Case 1: `mov bx, cs:[bx + disp16]` (`2e 8b 9f <lo> <hi>`)
    if bytes.len() >= 5 && bytes[..3] == [0x2e, 0x8b, 0x9f] {
        let tbl_off = u16::from_le_bytes([bytes[3], bytes[4]]);
        return Some((cs_base, tbl_off));
    }
    // Case 2: `mov ax, imm16; mov es, ax; mov bx, es:[bx + disp16]` (`b8 <seg:2> 8e c0 26 8b 9f <off:2>`)
    if bytes.len() >= 10
        && bytes[0] == 0xb8
        && bytes[3..5] == [0x8e, 0xc0]
        && bytes[5..8] == [0x26, 0x8b, 0x9f]
    {
        let seg = u16::from_le_bytes([bytes[1], bytes[2]]);
        let tbl_off = u16::from_le_bytes([bytes[8], bytes[9]]);
        if let Some(base) = linear_seg_to_file_offset(rom.len(), seg) {
            return Some((base, tbl_off));
        }
        return scan_bank_for_variant_b_table(rom, tbl_off);
    }
    // Case 3: `mov ax, imm16; mov es, ax; mov bx, es:[bx]` (`b8 <seg:2> 8e c0 26 8b 1f`)
    if bytes.len() >= 8
        && bytes[0] == 0xb8
        && bytes[3..5] == [0x8e, 0xc0]
        && bytes[5..8] == [0x26, 0x8b, 0x1f]
    {
        let seg = u16::from_le_bytes([bytes[1], bytes[2]]);
        if let Some(base) = linear_seg_to_file_offset(rom.len(), seg) {
            if is_valid_variant_b_table(rom, base, 0) {
                return Some((base, 0));
            }
        }
        return scan_bank_for_variant_b_table(rom, 0);
    }
    // Case 4: `mov bx, es:[bx + disp16]` (`26 8b 9f <off:2>`)
    if bytes.len() >= 5 && bytes[..3] == [0x26, 0x8b, 0x9f] {
        let tbl_off = u16::from_le_bytes([bytes[3], bytes[4]]);
        return scan_bank_for_variant_b_table(rom, tbl_off);
    }
    None
}

fn is_valid_variant_b_table(rom: &[u8], base: usize, tbl_off: u16) -> bool {
    let Some(e0) = read_cs_u16(rom, base, tbl_off) else {
        return false;
    };
    if e0 < 8 || !e0.is_multiple_of(2) || e0 > 512 {
        return false;
    }
    let Some(e1) = read_cs_u16(rom, base, tbl_off.wrapping_add(2)) else {
        return false;
    };
    if e1 <= e0 || e1 > 0x8000 {
        return false;
    }
    // Verify song 0 and song 1 headers have valid 4x3-byte (active in 0..=1) records
    for hdr_rel in [e0, e1] {
        let hdr = tbl_off.wrapping_add(hdr_rel);
        let mut any_active = false;
        for ch in 0..4u16 {
            let Some(act) = read_cs_u8(rom, base, hdr.wrapping_add(ch * 3)) else {
                return false;
            };
            if act != 0 && act != 0xff {
                return false;
            }
            if act == 0xff {
                any_active = true;
            }
        }
        if !any_active && hdr_rel == e1 {
            return false;
        }
    }
    true
}

fn scan_bank_for_variant_b_table(rom: &[u8], tbl_off: u16) -> Option<(usize, u16)> {
    for bank_base in (0..rom.len()).step_by(0x10000) {
        if is_valid_variant_b_table(rom, bank_base, tbl_off) {
            return Some((bank_base, tbl_off));
        }
    }
    None
}

fn is_variant_b_silent_stub(rom: &[u8], stream_base: usize, start_pc: u16) -> bool {
    let mut pc = start_pc;
    let mut muted = false;
    for _ in 0..64 {
        let Some(op) = read_cs_u8(rom, stream_base, pc) else {
            break;
        };
        pc = pc.wrapping_add(1);
        if op < 0x80 {
            if op != 0x7f && !muted {
                return false;
            }
            // Skip note/rest duration byte and optional tie opcode
            pc = pc.wrapping_add(1);
            if read_cs_u8(rom, stream_base, pc) == Some(0xf8) {
                pc = pc.wrapping_add(1);
            }
            continue;
        }
        match op {
            0xff => return true,
            0xe4 => {
                let cnt = read_cs_u8(rom, stream_base, pc).unwrap_or(0);
                pc = pc.wrapping_add(1);
                if cnt == 0 {
                    return true;
                }
            }
            0xe0..=0xe2 => {
                // Jump/call/ret: conservatively assume playable unless already proven silent
                return false;
            }
            0xe3 | 0xe5 | 0xf8 => {}
            0xf3 => {
                let v = read_cs_u8(rom, stream_base, pc).unwrap_or(15);
                pc = pc.wrapping_add(1);
                muted = (v & 0x0f) == 0;
            }
            0xf0 => {
                if let Some(wid) = read_cs_u8(rom, stream_base, pc) {
                    if wid < 32 {
                        pc = pc.wrapping_add(1);
                    }
                }
            }
            0xd0 | 0xd1 | 0xf1 | 0xf2 | 0xf4 | 0xf9 | 0xfd | 0xfe => {
                pc = pc.wrapping_add(1);
            }
            0xfa => {
                pc = pc.wrapping_add(2);
            }
            _ => {}
        }
    }
    false
}

fn parse_variant_b_tracks(rom: &[u8], stream_base: usize, tbl_off: u16) -> Vec<CompactV2Track> {
    let Some(e0) = read_cs_u16(rom, stream_base, tbl_off) else {
        return Vec::new();
    };
    if e0 < 4 || !e0.is_multiple_of(2) || e0 > 512 {
        return Vec::new();
    }
    let count = usize::from(e0 / 2);
    let mut tracks = Vec::new();
    for i in 0..count {
        let Some(rel_hdr) = read_cs_u16(rom, stream_base, tbl_off.wrapping_add((i * 2) as u16))
        else {
            continue;
        };
        let hdr = tbl_off.wrapping_add(rel_hdr);
        let mut channels = Vec::new();
        let mut valid = true;
        for ch in 0..4u8 {
            let entry = hdr.wrapping_add(u16::from(ch) * 3);
            let Some(active) = read_cs_u8(rom, stream_base, entry) else {
                valid = false;
                break;
            };
            if active != 0 && active != 0xff {
                valid = false;
                break;
            }
            if active == 0xff {
                let Some(rel_stream) = read_cs_u16(rom, stream_base, entry.wrapping_add(1)) else {
                    valid = false;
                    break;
                };
                // Relative to `entry + 3` (which equals `hdr + (ch+1)*3`)
                let stream_off = entry.wrapping_add(3).wrapping_add(rel_stream);
                if stream_base
                    .checked_add(usize::from(stream_off))
                    .is_none_or(|p| p >= rom.len())
                {
                    valid = false;
                    break;
                }
                channels.push((ch, stream_off));
            }
        }
        if !valid || channels.is_empty() {
            continue;
        }
        let all_silent = channels
            .iter()
            .all(|&(_, s)| is_variant_b_silent_stub(rom, stream_base, s));
        if all_silent {
            continue;
        }
        let is_sfx = channels.len() == 1;
        tracks.push(CompactV2Track {
            index: i,
            is_sfx,
            header_offset: stream_base + usize::from(hdr),
            channels,
        });
    }
    tracks
}

#[derive(Clone)]
struct ChannelState {
    hw_ch: u8,
    active: bool,
    pc: u16,
    ret_pc: u16,
    loop_pc: u16,
    loop_cnt: u8,
    dur: u8,
    gate_off: u8,
    detune: i16,
    transpose: i8,
    pitch: u16,
    lfo_base: u16,
    lfo_ptr: u16,
    lfo_timer: u16,
    env_base: u16,
    env_ptr: u16,
    env_timer: u8,
    /// Current hardware volume byte (`(L << 4) | R`).
    out_vol: u8,
    /// Combined attenuation (`(atten_l << 4) | atten_r`).
    atten_lr: u8,
    vol_atten: u8,
    pan_atten: u8,
    noise_enable: bool,
    noise_tap: u8,
    /// Flags: bit 2 = key-on, bit 3 = rest, bit 4 = tie, bit 5 = pitch dirty, bit 7 = vol dirty
    flags: u8,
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
            detune: 0,
            transpose: 0,
            pitch: 0,
            lfo_base: 0,
            lfo_ptr: 0,
            lfo_timer: 0,
            env_base: 0,
            env_ptr: 0,
            env_timer: 0,
            out_vol: 0,
            atten_lr: 0,
            vol_atten: 0,
            pan_atten: 0,
            noise_enable: false,
            noise_tap: 0,
            flags: 0,
        }
    }

    fn recompute_atten(&mut self) {
        let r = self.vol_atten.saturating_add(self.pan_atten & 0x0f).min(15);
        let l = self.vol_atten.saturating_add(self.pan_atten >> 4).min(15);
        self.atten_lr = (l << 4) | r;
    }
}

/// Synthesize one discovered compact jump-table PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_compact_v2_psg_track_wav(
    rom: &[u8],
    disc: &CompactV2Discovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "compact-v2-psg track index",
        value: track_index as u64,
    })?;

    let max_ticks = vblank_max_ticks(max_seconds) as u32;

    // Initialize 4 hardware waveforms from `wave_tbl_cs` (table of u16 pointers to 16-byte waves)
    let mut wave_ram = [0u8; 64];
    for ch in 0..4usize {
        let mut loaded = false;
        if let Some(w_ptr) = read_cs_u16(
            rom,
            disc.cs_base,
            disc.wave_tbl_cs.wrapping_add((ch * 2) as u16),
        ) {
            if let Some(pos) = disc.cs_base.checked_add(usize::from(w_ptr)) {
                if let Some(slice) = rom.get(pos..pos + 16) {
                    wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(slice);
                    loaded = true;
                }
            }
        }
        if !loaded {
            wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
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

            // Phase 1: Fetch next note/commands if dur == 0
            if ch.dur == 0 {
                let mut cmds = 0usize;
                while cmds < MAX_COMMANDS_PER_TICK && ch.active {
                    cmds += 1;
                    let Some(op) = read_cs_u8(rom, disc.stream_base, ch.pc) else {
                        ch.active = false;
                        break;
                    };
                    ch.pc = ch.pc.wrapping_add(1);

                    if op < 0x80 {
                        if op == 0x7f {
                            // Rest
                            ch.flags |= 0x08 | 0x80;
                            ch.out_vol = 0;
                        } else {
                            ch.flags &= !0x08;
                            let note_idx = op.wrapping_add(ch.transpose as u8);
                            let p_off = disc
                                .pitch_tbl_cs
                                .wrapping_add(u16::from(note_idx).wrapping_mul(2));
                            let base_pitch = read_cs_u16(rom, disc.cs_base, p_off).unwrap_or(0);
                            ch.pitch = base_pitch.wrapping_add(ch.detune as u16);
                            ch.flags |= 0x20;
                        }
                        ch.dur = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(1);
                        ch.pc = ch.pc.wrapping_add(1);

                        // Key-on envelope/LFO reset if not rest and not tied
                        if ch.flags & 0x08 == 0 && ch.flags & 0x10 == 0 {
                            ch.flags |= 0x04;
                            ch.lfo_ptr = ch.lfo_base;
                            ch.lfo_timer = 0;
                            ch.env_ptr = ch.env_base;
                            ch.env_timer = 0;
                        }

                        // Check for trailing tie opcode `0xF8`
                        if read_cs_u8(rom, disc.stream_base, ch.pc) == Some(0xf8) {
                            ch.flags |= 0x10;
                            ch.pc = ch.pc.wrapping_add(1);
                        } else {
                            ch.flags &= !0x10;
                        }
                        break;
                    }

                    match op {
                        0xd0 => {
                            let v = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.noise_enable = v != 0;
                        }
                        0xd1 => {
                            let v = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.noise_tap = v & 7;
                        }
                        0xe0 => {
                            let rel = read_cs_u16(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(2).wrapping_add(rel);
                        }
                        0xe1 => {
                            let rel = read_cs_u16(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            let ret = ch.pc.wrapping_add(2);
                            ch.ret_pc = ret;
                            ch.pc = ret.wrapping_add(rel);
                        }
                        0xe2 => {
                            if ch.ret_pc != 0 {
                                ch.pc = ch.ret_pc;
                            } else {
                                ch.active = false;
                                break;
                            }
                        }
                        0xe3 => {
                            ch.loop_pc = ch.pc;
                            ch.loop_cnt = 1;
                        }
                        0xe4 => {
                            let cnt = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            if cnt == 0 {
                                ch.pc = ch.loop_pc;
                            } else if ch.loop_cnt < cnt {
                                ch.loop_cnt = ch.loop_cnt.wrapping_add(1);
                                ch.pc = ch.loop_pc;
                            }
                        }
                        0xe5 => {}
                        0xf0 => {
                            // Waveform select in some revisions (1 byte arg if < 0x80)
                            if let Some(wid) = read_cs_u8(rom, disc.stream_base, ch.pc) {
                                if wid < 32 {
                                    ch.pc = ch.pc.wrapping_add(1);
                                    if let Some(w_ptr) = read_cs_u16(
                                        rom,
                                        disc.cs_base,
                                        disc.wave_tbl_cs.wrapping_add(u16::from(wid) * 2),
                                    ) {
                                        if let Some(pos) =
                                            disc.cs_base.checked_add(usize::from(w_ptr))
                                        {
                                            if let Some(slice) = rom.get(pos..pos + 16) {
                                                let base = usize::from(ch.hw_ch) * 16;
                                                if wave_ram[base..base + 16] != *slice {
                                                    wave_ram[base..base + 16]
                                                        .copy_from_slice(slice);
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
                            }
                        }
                        0xf1 => {
                            let id = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.env_base = read_cs_u16(
                                rom,
                                disc.cs_base,
                                disc.env_tbl_cs.wrapping_add(u16::from(id) * 2),
                            )
                            .unwrap_or(0);
                        }
                        0xf2 => {
                            let id = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.lfo_base = read_cs_u16(
                                rom,
                                disc.cs_base,
                                disc.lfo_tbl_cs.wrapping_add(u16::from(id) * 2),
                            )
                            .unwrap_or(0);
                        }
                        0xf3 => {
                            let v = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(15);
                            ch.pc = ch.pc.wrapping_add(1);
                            ch.vol_atten = 15u8.saturating_sub(v & 0x0f);
                            ch.recompute_atten();
                        }
                        0xf4 => {
                            let p = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0) as i8;
                            ch.pc = ch.pc.wrapping_add(1);
                            if let Some(pan_cs) = disc.pan_tbl_cs {
                                let off = pan_cs.wrapping_add(p as i16 as u16);
                                ch.pan_atten = read_cs_u8(rom, disc.cs_base, off).unwrap_or(0);
                            } else {
                                ch.pan_atten = 0;
                            }
                            ch.recompute_atten();
                        }
                        0xf8 => {
                            ch.flags |= 0x10;
                        }
                        0xf9 => {
                            ch.gate_off = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0);
                            ch.pc = ch.pc.wrapping_add(1);
                        }
                        0xfa => {
                            ch.detune =
                                read_cs_u16(rom, disc.stream_base, ch.pc).unwrap_or(0) as i16;
                            ch.pc = ch.pc.wrapping_add(2);
                        }
                        0xfd => {
                            let tr = read_cs_u8(rom, disc.stream_base, ch.pc).unwrap_or(0) as i8;
                            ch.pc = ch.pc.wrapping_add(1);
                            if tr == 0 {
                                ch.transpose = 0;
                            } else {
                                ch.transpose = ch.transpose.wrapping_add(tr);
                            }
                        }
                        0xfe => {
                            ch.pc = ch.pc.wrapping_add(1);
                        }
                        0xff => {
                            ch.active = false;
                            ch.out_vol = 0;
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
            } else {
                ch.flags &= !0x04;
            }

            if !ch.active {
                continue;
            }

            // Phase 2: Step duration, gate-off, volume envelope, and pitch LFO
            let cur_dur = ch.dur;
            ch.dur = ch.dur.saturating_sub(1);

            if ch.flags & 0x08 == 0 {
                if ch.flags & 0x10 == 0 && cur_dur == ch.gate_off && ch.gate_off != 0 {
                    ch.flags |= 0x08 | 0x80;
                    ch.out_vol = 0;
                } else {
                    // Volume envelope (or direct attenuated volume when no 0xF1 envelope is active)
                    if ch.env_ptr == 0 {
                        if ch.flags & 0x04 != 0 {
                            let out_r = 15u8.saturating_sub(ch.atten_lr & 0x0f);
                            let out_l = 15u8.saturating_sub(ch.atten_lr >> 4);
                            ch.out_vol = (out_l << 4) | out_r;
                            ch.flags |= 0x80;
                        }
                    } else if ch.env_timer == 0 {
                        for _ in 0..8 {
                            let step = read_cs_u8(rom, disc.cs_base, ch.env_ptr).unwrap_or(0);
                            ch.env_ptr = ch.env_ptr.wrapping_add(1);
                            if step == 0 {
                                break;
                            }
                            if step == 0xff {
                                let rel = read_cs_u16(rom, disc.cs_base, ch.env_ptr).unwrap_or(0);
                                ch.env_ptr = ch.env_ptr.wrapping_add(2).wrapping_add(rel);
                                continue;
                            }
                            ch.env_timer = step;
                            let v = read_cs_u8(rom, disc.cs_base, ch.env_ptr).unwrap_or(0) & 0x0f;
                            ch.env_ptr = ch.env_ptr.wrapping_add(1);
                            let out_r = v.saturating_sub(ch.atten_lr & 0x0f);
                            let out_l = v.saturating_sub(ch.atten_lr >> 4);
                            ch.out_vol = (out_l << 4) | out_r;
                            ch.flags |= 0x80;
                            break;
                        }
                    }
                    ch.env_timer = ch.env_timer.saturating_sub(1);

                    // Pitch LFO
                    if ch.lfo_timer == 0 && ch.lfo_ptr != 0 {
                        for _ in 0..8 {
                            let step = read_cs_u16(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0);
                            ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2);
                            if step == 0 {
                                break;
                            }
                            if step == 0xffff {
                                let rel = read_cs_u16(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0);
                                ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2).wrapping_add(rel);
                                continue;
                            }
                            ch.lfo_timer = step;
                            let delta = read_cs_u16(rom, disc.cs_base, ch.lfo_ptr).unwrap_or(0);
                            ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2);
                            ch.pitch = ch.pitch.wrapping_add(delta);
                            ch.flags |= 0x20;
                            break;
                        }
                    }
                    ch.lfo_timer = ch.lfo_timer.saturating_sub(1);
                }
            }

            // Phase 3: Hardware writes
            if ch.hw_ch == 3 && ch.flags & 0x04 != 0 {
                if ch.noise_enable {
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
                            value: 0x18 | (ch.noise_tap & 7),
                        },
                    });
                } else if snd_ctrl & 0x80 != 0 {
                    snd_ctrl &= !0x80;
                    events.push(CycleEvent {
                        cycle,
                        action: Action::Write {
                            port: 0x90,
                            value: snd_ctrl,
                        },
                    });
                    events.push(CycleEvent {
                        cycle,
                        action: Action::Write {
                            port: 0x8e,
                            value: ch.noise_tap & 7,
                        },
                    });
                }
            }
            if ch.flags & 0x20 != 0 {
                ch.flags &= !0x20;
                let p = ch.pitch.min(0x07ff);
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
            if ch.flags & 0x80 != 0 {
                ch.flags &= !0x80;
                events.push(CycleEvent {
                    cycle,
                    action: Action::Write {
                        port: 0x88 + ch.hw_ch,
                        value: ch.out_vol,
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

    fn build_synthetic_compact_v2_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x10000];
        // Place song table loader (`mov si, cs:[bx+0x0500]; add si, 0x0500`) at 0x0100
        rom[0x100..0x109].copy_from_slice(&[0x2e, 0x8b, 0xb7, 0x00, 0x05, 0x81, 0xc6, 0x00, 0x05]);
        // Place pitch ref (`shl bx, 1; mov ax, cs:[bx+0x0300]`) at 0x0140
        rom[0x140..0x147].copy_from_slice(&[0xd1, 0xe3, 0x2e, 0x8b, 0x87, 0x00, 0x03]);
        // Place SUB_D0_SIG + jt_cs=0x020f + jmp ax at 0x0200 (so cs_base = 0)
        rom[0x200..0x20b].copy_from_slice(&SUB_D0_SIG);
        rom[0x20b..0x20d].copy_from_slice(&0x020fu16.to_le_bytes());
        rom[0x20d..0x20f].copy_from_slice(&[0xff, 0xe0]);
        // Jump table at 0x020f (48 words): set op 0xf1 -> 0x0280, op 0xf2 -> 0x0290, op 0xf4 -> 0x02a0
        let jt = 0x020f;
        rom[jt + (0xf1 - 0xd0) * 2..jt + (0xf1 - 0xd0) * 2 + 2]
            .copy_from_slice(&0x0280u16.to_le_bytes());
        rom[jt + (0xf2 - 0xd0) * 2..jt + (0xf2 - 0xd0) * 2 + 2]
            .copy_from_slice(&0x0290u16.to_le_bytes());
        rom[jt + (0xf4 - 0xd0) * 2..jt + (0xf4 - 0xd0) * 2 + 2]
            .copy_from_slice(&0x02a0u16.to_le_bytes());
        // Handlers with env_tbl=0x0400, lfo_tbl=0x0420, pan_tbl=0x0440
        rom[0x280..0x285].copy_from_slice(&[0x2e, 0x8b, 0x87, 0x00, 0x04]);
        rom[0x290..0x295].copy_from_slice(&[0x2e, 0x8b, 0x87, 0x20, 0x04]);
        rom[0x2a0..0x2a5].copy_from_slice(&[0x2e, 0x8a, 0x87, 0x40, 0x04]);
        // Wave copy ref (`shl bx, 1; lea si, [0x0460]`) at 0x02b0
        rom[0x2b0..0x2b6].copy_from_slice(&[0xd1, 0xe3, 0x8d, 0x36, 0x60, 0x04]);

        // Pitch table at 0x0300
        for i in 0..96usize {
            let val = (0x0200 + i * 12).min(0x07f0) as u16;
            rom[0x300 + i * 2..0x300 + i * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        // Env table at 0x0400 -> env 0 at 0x0410: (8 ticks, vol 15), (0 end)
        rom[0x400..0x402].copy_from_slice(&0x0410u16.to_le_bytes());
        rom[0x410..0x413].copy_from_slice(&[8, 15, 0]);
        // LFO table at 0x0420 -> lfo 0 at 0x0430: (0 end)
        rom[0x420..0x422].copy_from_slice(&0x0430u16.to_le_bytes());
        // Wave table at 0x0460 -> 4 pointers to square wave at 0x0480
        for ch in 0..4 {
            rom[0x460 + ch * 2..0x460 + ch * 2 + 2].copy_from_slice(&0x0480u16.to_le_bytes());
        }
        rom[0x480..0x488].fill(0xff);
        rom[0x488..0x490].fill(0x00);

        // Song table at 0x0500: 2 entries (dummy + song 1), e0 = 4
        rom[0x500..0x502].copy_from_slice(&0x0004u16.to_le_bytes());
        rom[0x502..0x504].copy_from_slice(&0x0008u16.to_le_bytes());
        // Song 0 at 0x0504: ch1 -> 0x050c (0xff)
        rom[0x504] = 1;
        rom[0x505..0x507].copy_from_slice(&0x0005u16.to_le_bytes());
        rom[0x507] = 0;
        rom[0x50c] = 0xff;
        // Song 1 at 0x0508: ch1 -> rel +0x10 (at 0x051b)
        rom[0x508] = 1;
        rom[0x509..0x50b].copy_from_slice(&0x0010u16.to_le_bytes());
        rom[0x50b] = 0;
        // Stream at 0x051b: env 0, vol 15, note 0x20 dur 15, note 0x24 dur 15, end
        let stream: [u8; 9] = [0xf1, 0x00, 0xf3, 0x0f, 0x20, 15, 0x24, 15, 0xff];
        rom[0x51b..0x51b + stream.len()].copy_from_slice(&stream);
        rom
    }

    #[test]
    fn compact_v2_psg_discover_and_render_synthetic() {
        let rom = build_synthetic_compact_v2_rom();
        let disc = discover_compact_v2_psg(&rom).expect("should discover synthetic compact_v2_psg");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_compact_v2_psg_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let peak = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }

    #[test]
    fn compact_v2_psg_d0_01_sfx_without_envelope_is_audible() {
        let mut rom = build_synthetic_compact_v2_rom();
        // Song 1 at 0x0508: tag 6 (SFX on hw_ch=1) -> rel +0x10 (at 0x051b)
        rom[0x508] = 6;
        // Stream without any 0xF1 envelope: `d0 01 <note> <dur> ff`
        let sfx: [u8; 5] = [0xd0, 0x01, 0x20, 15, 0xff];
        rom[0x51b..0x51b + sfx.len()].copy_from_slice(&sfx);

        let disc = discover_compact_v2_psg(&rom).expect("should discover synthetic compact_v2_psg");
        assert_eq!(disc.tracks.len(), 1);
        assert!(disc.tracks[0].is_sfx);
        let wav = render_compact_v2_psg_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        let peak = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            peak > 500,
            "expected audible PCM for 0xD0 0x01 SFX without 0xF1 envelope, got peak={peak}"
        );
    }
}
