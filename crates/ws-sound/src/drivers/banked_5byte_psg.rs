//! 5-byte-table multi-envelope PSG sound driver discovery and bounded preview synthesizer.
//!
//! Architecture:
//! - Driver code and lookup tables reside in a 64 KiB resident segment (typically `0xE000`).
//! - BGM and SFX directory tables use 5-byte entries: entry `0` holds the song count (`u16`),
//!   and entries `1..=count` hold `(header_offset: u16, data_segment: u16, priority: u8)`.
//! - Each BGM header has 8 x 3-byte slot records `(init_vol: u8, seq_ptr: u16)`; each SFX
//!   header has 4 x 3-byte slot records. Nonzero `init_vol` activates the slot.
//! - Track streams encode notes `0x00..=0x4F` (followed by 1-byte duration), commands
//!   `0x50..=0x7F`, and rests `0x80..=0xFF` (duration `byte.wrapping_add(0x81)`).
//! - Six independent per-note macro envelopes (volume, waveform, stereo pan, note arpeggio,
//!   fine pitch, detune) plus fractional fixed-point tempo accumulator (`8.8`).

#![forbid(unsafe_code)]

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Maximum entries scanned from either BGM or SFX directory tables.
const MAX_DIR_ENTRIES: usize = 256;
/// Maximum sequence opcodes processed per slot per VBlank tick.
const MAX_OPS_PER_TICK: usize = 256;
/// Trailing silence ticks after all slots finish.
const SILENCE_TAIL_TICKS: usize = 15;

/// Signature in the BGM loader (`0x0107`):
/// `test word ptr [0x24a], 0x2000; jz +7; cmp [0x240], al; jnz +1; ret; mov [0x240], al`
const BGM_LOADER_SIG: &[u8] = &[
    0xf7, 0x06, 0x4a, 0x02, 0x00, 0x20, 0x74, 0x07, 0x38, 0x06, 0x40, 0x02, 0x75, 0x01, 0xc3, 0xa2,
    0x40, 0x02,
];

/// One discovered BGM or SFX entry.
#[derive(Debug, Clone)]
pub struct Banked5ByteSong {
    pub song_id: u16,
    pub is_sfx: bool,
    pub data_segment: u16,
    pub header_offset: u16,
    pub file_offset: usize,
    pub slots: Vec<(u8, u8, u16)>, // (slot_idx, init_vol, seq_ptr)
}

/// Complete discovery result for the 5-byte-table multi-envelope PSG driver.
#[derive(Debug, Clone)]
pub struct Banked5ByteDiscovery {
    pub driver_seg_offset: usize,
    pub bgm_table: u16,
    pub sfx_table: u16,
    pub pitch_table: u16,
    pub noise_pitch_table: u16,
    pub vol_env_table: u16,
    pub wave_table: u16,
    pub wave_env_table: u16,
    pub pan_table: u16,
    pub pan_env_table: u16,
    pub arp_env_table: u16,
    pub fine_env_table: u16,
    pub detune_env_table: u16,
    pub songs: Vec<Banked5ByteSong>,
}

impl Banked5ByteDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, song)| {
                let mut hw_ch: Vec<u8> = song.slots.iter().map(|&(s, _, _)| s & 3).collect();
                hw_ch.sort_unstable();
                hw_ch.dedup();
                let (kind, name, estimated_seconds) = if song.is_sfx {
                    sfx_num += 1;
                    ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
                } else {
                    bgm_num += 1;
                    ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
                };
                DiscoveredTrack {
                    index: idx,
                    name,
                    offset: song.file_offset,
                    first_track: song.song_id,
                    track_count: song.slots.len() as u16,
                    channels: hw_ch,
                    estimated_seconds,
                    kind,
                }
            })
            .collect()
    }
}

/// True when a sequence stream terminates (`0x7F 0x00 0x00` or `0x78`) immediately without notes.
fn is_immediate_stop_stub(data_seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    for _ in 0..16 {
        let Some(&b) = data_seg.get(pos) else {
            return true;
        };
        if b < 0x50 {
            return false; // note!
        }
        if b >= 0x80 {
            pos = pos.saturating_add(1); // rest
            continue;
        }
        match b {
            0x50..=0x5d | 0x7c => pos = pos.saturating_add(2),
            0x5e => {
                let arg = data_seg.get(pos + 1).copied().unwrap_or(0);
                pos = pos.saturating_add(if (arg & 0x7f) == 0 { 2 } else { 3 });
            }
            0x78 => return true,
            0x79 | 0x7a | 0x7d | 0x7e => return false,
            0x7b => pos = pos.saturating_add(1),
            0x7f => {
                let target = read_u16_le(data_seg, pos + 1).unwrap_or(0);
                return target == 0;
            }
            _ => pos = pos.saturating_add(1),
        }
    }
    false
}

fn scan_directory(
    rom: &[u8],
    drv_seg: &[u8],
    dir_off: u16,
    is_sfx: bool,
    out: &mut Vec<Banked5ByteSong>,
) {
    let base = usize::from(dir_off);
    let Some(raw_count) = read_u16_le(drv_seg, base) else {
        return;
    };
    let count = usize::from(raw_count).min(MAX_DIR_ENTRIES);
    let slot_count = if is_sfx { 4 } else { 8 };

    for idx in 0..count {
        let entry_off = base.saturating_add((idx + 1) * 5);
        let Some(hdr_off) = read_u16_le(drv_seg, entry_off) else {
            break;
        };
        let Some(data_seg_num) = read_u16_le(drv_seg, entry_off + 2) else {
            break;
        };
        let Some(data_file_off) = linear_seg_to_file_offset(rom.len(), data_seg_num) else {
            continue;
        };
        let data_end = data_file_off.saturating_add(0x10000).min(rom.len());
        let data_seg = &rom[data_file_off..data_end];

        let mut slots = Vec::new();
        for s in 0..slot_count {
            let rec = usize::from(hdr_off).saturating_add(s * 3);
            let Some(&vol) = data_seg.get(rec) else {
                break;
            };
            let Some(seq_ptr) = read_u16_le(data_seg, rec + 1) else {
                break;
            };
            if vol != 0 && usize::from(seq_ptr) < data_seg.len() {
                slots.push((s as u8, vol, seq_ptr));
            }
        }
        if slots.is_empty() {
            continue;
        }
        if slots
            .iter()
            .all(|&(_, _, sp)| is_immediate_stop_stub(data_seg, sp))
        {
            continue;
        }
        out.push(Banked5ByteSong {
            song_id: idx as u16,
            is_sfx,
            data_segment: data_seg_num,
            header_offset: hdr_off,
            file_offset: data_file_off.saturating_add(usize::from(hdr_off)),
            slots,
        });
    }
}

/// Discover the 5-byte-table multi-envelope PSG driver in `rom`.
pub fn discover_banked_5byte_psg(rom: &[u8]) -> Result<Banked5ByteDiscovery> {
    if rom.len() < 0x20000 {
        return Err(Error::Malformed(
            "ROM too small for 5-byte-table PSG".into(),
        ));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], BGM_LOADER_SIG) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        let seg_off = match_pos & !0xffffusize;
        let seg_end = seg_off.saturating_add(0x10000).min(rom.len());
        let drv_seg = &rom[seg_off..seg_end];

        // Extract bgm_table from `mov di, <bgm_table>; mov ax, es:[bx+di]` (`bf <lo> <hi> 26 8b 01`)
        let local = match_pos - seg_off;
        let win = &drv_seg[local..local.saturating_add(64).min(drv_seg.len())];
        let bgm_table = win.windows(6).find_map(|w| {
            if w[0] == 0xbf && w[3] == 0x26 && w[4] == 0x8b && w[5] == 0x01 {
                Some(u16::from_le_bytes([w[1], w[2]]))
            } else {
                None
            }
        });
        let Some(bgm_table) = bgm_table else {
            continue;
        };

        // Extract sfx_table from `0x01c8` (`bf <lo> <hi>` after `b8 00 e0 8e c0`)
        let sfx_win_start = local.saturating_add(0x80).min(drv_seg.len());
        let sfx_win_end = local.saturating_add(0x180).min(drv_seg.len());
        let sfx_table = drv_seg[sfx_win_start..sfx_win_end]
            .windows(8)
            .find_map(|w| {
                if w[0] == 0xb8
                    && w[1] == 0x00
                    && w[2] == 0xe0
                    && w[3] == 0x8e
                    && w[4] == 0xc0
                    && w[5] == 0xbf
                {
                    Some(u16::from_le_bytes([w[6], w[7]]))
                } else {
                    None
                }
            })
            .unwrap_or(0x3738);

        let mut songs = Vec::new();
        scan_directory(rom, drv_seg, bgm_table, false, &mut songs);
        scan_directory(rom, drv_seg, sfx_table, true, &mut songs);
        if songs.is_empty() {
            continue;
        }

        return Ok(Banked5ByteDiscovery {
            driver_seg_offset: seg_off,
            bgm_table,
            sfx_table,
            pitch_table: 0x0bd4,
            noise_pitch_table: 0x1054,
            vol_env_table: 0x14d4,
            wave_table: 0x1f1c,
            wave_env_table: 0x271c,
            pan_table: 0x2922,
            pan_env_table: 0x2932,
            arp_env_table: 0x2a50,
            fine_env_table: 0x323f,
            detune_env_table: 0x348a,
            songs,
        });
    }

    Err(Error::Malformed(
        "5-byte-table multi-envelope PSG driver not found".into(),
    ))
}

#[derive(Clone, Default)]
struct MacroEnv {
    ptr: u16,
    cnt: u8,
    loop_cnt: u8,
    val: u8,
}

#[derive(Clone)]
struct SlotState {
    active: bool,
    slot_idx: u8,
    is_sfx: bool,
    noise: bool,
    tie: bool,
    seq_ptr: u16,
    ret_addr: u16,
    loop_stack: [u8; 2],
    dur_acc: u16,
    cur_note: u8,
    prev_note: u8,
    vol_param: u8, // hi nibble = init_vol, lo nibble = scaled track vol
    cur_vol: u8,
    vol_env_id: u8,
    vol_env_ptr: u16,
    vol_env_cnt: u8,
    vol_env_loop: u8,
    vol_env_val: u8, // packed (l << 4) | r
    wave_env_id: u8,
    wave_env: MacroEnv,
    pan_env_id: u8,
    pan_env: MacroEnv,
    pan_val: u8,
    arp_env_id: u8,
    arp_env: MacroEnv,
    fine_env_id: u8,
    fine_env: MacroEnv,
    detune_env_id: u8,
    detune_env: MacroEnv,
}

impl SlotState {
    fn new(slot_idx: u8, init_vol: u8, seq_ptr: u16, is_sfx: bool) -> Self {
        Self {
            active: true,
            slot_idx,
            is_sfx,
            noise: false,
            tie: false,
            seq_ptr,
            ret_addr: seq_ptr,
            loop_stack: [0; 2],
            dur_acc: 0x0100,
            cur_note: 0xff,
            prev_note: 0xff,
            vol_param: init_vol.wrapping_shl(4) | (init_vol & 0x0f),
            cur_vol: init_vol & 0x0f,
            vol_env_id: 0,
            vol_env_ptr: 0,
            vol_env_cnt: 0,
            vol_env_loop: 0,
            vol_env_val: 0xff,
            wave_env_id: 0,
            wave_env: MacroEnv::default(),
            pan_env_id: 0xff,
            pan_env: MacroEnv::default(),
            pan_val: 0xcc,
            arp_env_id: 0,
            arp_env: MacroEnv::default(),
            fine_env_id: 0,
            fine_env: MacroEnv::default(),
            detune_env_id: 0,
            detune_env: MacroEnv::default(),
        }
    }

    fn trigger_note_envelopes(&mut self, drv_seg: &[u8], disc: &Banked5ByteDiscovery) {
        // Volume envelope (3-byte steps: r, l, dur)
        let vp_off =
            usize::from(disc.vol_env_table).saturating_add(usize::from(self.vol_env_id) * 2);
        if let Some(ptr) = read_u16_le(drv_seg, vp_off) {
            let p = usize::from(ptr);
            if let Some(s) = drv_seg.get(p..p + 3) {
                self.vol_env_val = (s[0] & 0x0f) | (s[1] << 4);
                self.vol_env_cnt = s[2].wrapping_add(1);
                self.vol_env_ptr = ptr.wrapping_add(3);
                self.vol_env_loop = 0;
            }
        }
        // Wave envelope (2-byte steps: wave_id, dur)
        let wp_off =
            usize::from(disc.wave_env_table).saturating_add(usize::from(self.wave_env_id) * 2);
        if let Some(ptr) = read_u16_le(drv_seg, wp_off) {
            let p = usize::from(ptr);
            if let Some(s) = drv_seg.get(p..p + 2) {
                self.wave_env.val = s[0];
                self.wave_env.cnt = s[1].wrapping_add(1);
                self.wave_env.ptr = ptr.wrapping_add(2);
                self.wave_env.loop_cnt = 0;
            }
        }
        // Pan envelope
        if self.pan_env_id != 0xff {
            let pp_off =
                usize::from(disc.pan_env_table).saturating_add(usize::from(self.pan_env_id) * 2);
            if let Some(ptr) = read_u16_le(drv_seg, pp_off) {
                let p = usize::from(ptr);
                if let Some(s) = drv_seg.get(p..p + 2) {
                    let idx = usize::from(s[0] & 0x0f);
                    self.pan_val = drv_seg
                        .get(usize::from(disc.pan_table).saturating_add(idx))
                        .copied()
                        .unwrap_or(0xcc);
                    self.pan_env.cnt = s[1].wrapping_add(1);
                    self.pan_env.ptr = ptr.wrapping_add(2);
                    self.pan_env.loop_cnt = 0;
                }
            }
        }
        // Arp / fine / detune envelopes (2-byte steps: signed_val, dur)
        for (table, id, env) in [
            (disc.arp_env_table, self.arp_env_id, &mut self.arp_env),
            (disc.fine_env_table, self.fine_env_id, &mut self.fine_env),
            (
                disc.detune_env_table,
                self.detune_env_id,
                &mut self.detune_env,
            ),
        ] {
            let off = usize::from(table).saturating_add(usize::from(id) * 2);
            if let Some(ptr) = read_u16_le(drv_seg, off) {
                let p = usize::from(ptr);
                if let Some(s) = drv_seg.get(p..p + 2) {
                    env.val = s[0];
                    env.cnt = s[1].wrapping_add(1);
                    env.ptr = ptr.wrapping_add(2);
                    env.loop_cnt = 0;
                }
            }
        }
    }

    fn step_2byte_env(drv_seg: &[u8], env: &mut MacroEnv, sentinel: u8) -> bool {
        if env.cnt == 0 {
            return false;
        }
        env.cnt -= 1;
        if env.cnt != 0 {
            return false;
        }
        let mut p = usize::from(env.ptr);
        let Some(&b0) = drv_seg.get(p) else {
            return false;
        };
        if b0 == sentinel {
            let back = drv_seg.get(p + 1).copied().unwrap_or(0);
            if back == 0 {
                return false;
            }
            let lcnt = drv_seg.get(p + 2).copied().unwrap_or(0xff);
            if lcnt != 0xff {
                if env.loop_cnt == 0 {
                    env.loop_cnt = lcnt.saturating_add(1);
                }
                env.loop_cnt = env.loop_cnt.saturating_sub(1);
                if env.loop_cnt == 0 {
                    return false;
                }
            }
            p = p.saturating_sub(usize::from(back));
        }
        if let Some(s) = drv_seg.get(p..p + 2) {
            env.val = s[0];
            env.cnt = s[1];
            env.ptr = (p as u16).wrapping_add(2);
            return true;
        }
        false
    }

    fn update_envelopes(&mut self, drv_seg: &[u8], disc: &Banked5ByteDiscovery) {
        self.cur_vol = self.vol_param & 0x0f;
        if self.pan_env_id == 0xff {
            self.pan_val = drv_seg
                .get(usize::from(disc.pan_table).saturating_add(8))
                .copied()
                .unwrap_or(0xcc);
        }
        // Volume envelope (3-byte steps, sentinel 0xff)
        if self.vol_env_cnt != 0 {
            self.vol_env_cnt -= 1;
            if self.vol_env_cnt == 0 {
                let mut p = usize::from(self.vol_env_ptr);
                let mut ok = true;
                if drv_seg.get(p).copied() == Some(0xff) {
                    let back = drv_seg.get(p + 1).copied().unwrap_or(0);
                    let lcnt = drv_seg.get(p + 2).copied().unwrap_or(0xff);
                    if back == 0 {
                        ok = false;
                    } else {
                        if lcnt != 0xff {
                            if self.vol_env_loop == 0 {
                                self.vol_env_loop = lcnt.saturating_add(1);
                            }
                            self.vol_env_loop = self.vol_env_loop.saturating_sub(1);
                            if self.vol_env_loop == 0 {
                                ok = false;
                            }
                        }
                        p = p.saturating_sub(usize::from(back));
                    }
                }
                if ok {
                    if let Some(s) = drv_seg.get(p..p + 3) {
                        self.vol_env_val = (s[0] & 0x0f) | (s[1] << 4);
                        self.vol_env_cnt = s[2];
                        self.vol_env_ptr = (p as u16).wrapping_add(3);
                    }
                }
            }
        }
        Self::step_2byte_env(drv_seg, &mut self.wave_env, 0xff);
        if Self::step_2byte_env(drv_seg, &mut self.pan_env, 0xff) {
            let idx = usize::from(self.pan_env.val & 0x0f);
            self.pan_val = drv_seg
                .get(usize::from(disc.pan_table).saturating_add(idx))
                .copied()
                .unwrap_or(0xcc);
        }
        Self::step_2byte_env(drv_seg, &mut self.arp_env, 0x80);
        Self::step_2byte_env(drv_seg, &mut self.fine_env, 0x80);
        Self::step_2byte_env(drv_seg, &mut self.detune_env, 0x80);
    }

    fn tick(
        &mut self,
        drv_seg: &[u8],
        data_seg: &[u8],
        disc: &Banked5ByteDiscovery,
        bgm_tempo: &mut u16,
    ) {
        if !self.active {
            return;
        }
        let step = if self.is_sfx { 0x0100 } else { *bgm_tempo };
        let prev = self.dur_acc;
        self.dur_acc = self.dur_acc.wrapping_sub(step);
        if self.dur_acc != 0 && prev >= step {
            self.update_envelopes(drv_seg, disc);
            return;
        }

        for _ in 0..MAX_OPS_PER_TICK {
            if !self.active {
                break;
            }
            let pos = usize::from(self.seq_ptr);
            let Some(&b) = data_seg.get(pos) else {
                self.active = false;
                break;
            };
            self.seq_ptr = self.seq_ptr.wrapping_add(1);

            let dur_byte = if b < 0x50 {
                // Note event
                if (self.cur_note & 0x80) == 0 {
                    self.prev_note = self.cur_note;
                }
                self.cur_note = b;
                if !self.tie {
                    self.trigger_note_envelopes(drv_seg, disc);
                }
                self.update_envelopes(drv_seg, disc);
                let d = data_seg
                    .get(usize::from(self.seq_ptr))
                    .copied()
                    .unwrap_or(1);
                self.seq_ptr = self.seq_ptr.wrapping_add(1);
                d
            } else if b >= 0x80 {
                // Rest event
                self.cur_note = b;
                self.update_envelopes(drv_seg, disc);
                b.wrapping_add(0x81)
            } else {
                // Command 0x50..=0x7F
                let arg_pos = usize::from(self.seq_ptr);
                match b {
                    0x50 => {
                        // Tempo
                        let bpm = u32::from(data_seg.get(arg_pos).copied().unwrap_or(120));
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                        let t = ((bpm * 0x6400) / 0x249f).clamp(1, 0xffff) as u16;
                        *bgm_tempo = t;
                    }
                    0x51 => {
                        self.tie = data_seg.get(arg_pos).copied().unwrap_or(0) != 0;
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x52 => {
                        let v = u32::from(data_seg.get(arg_pos).copied().unwrap_or(0x80));
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                        let hi = u32::from(self.vol_param & 0xf0);
                        let scaled = ((v * hi) / 0xf0).min(15) as u8;
                        self.vol_param = (self.vol_param & 0xf0) | scaled;
                    }
                    0x53 => {
                        self.vol_env_id = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x54 => {
                        self.wave_env_id = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x55 => {
                        self.pan_env_id = data_seg.get(arg_pos).copied().unwrap_or(0xff);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x56 => {
                        self.arp_env_id = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x57 => {
                        self.fine_env_id = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x58 => {
                        self.detune_env_id = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x59..=0x5c => {
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x5d => {
                        self.noise = data_seg.get(arg_pos).copied().unwrap_or(0) != 0;
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                    }
                    0x5e => {
                        let a0 = data_seg.get(arg_pos).copied().unwrap_or(0);
                        self.seq_ptr =
                            self.seq_ptr
                                .wrapping_add(if (a0 & 0x7f) == 0 { 1 } else { 2 });
                    }
                    0x78 => {
                        self.active = false;
                        return;
                    }
                    0x79 => {
                        if let Some(target) = read_u16_le(data_seg, arg_pos) {
                            self.seq_ptr = target;
                        }
                    }
                    0x7a => {
                        let ret = self.seq_ptr.wrapping_add(2);
                        let target = read_u16_le(data_seg, arg_pos).unwrap_or(ret);
                        self.ret_addr = ret;
                        self.seq_ptr = target;
                    }
                    0x7b => {
                        self.seq_ptr = self.ret_addr;
                    }
                    0x7c => {
                        let cnt = data_seg.get(arg_pos).copied().unwrap_or(1);
                        self.seq_ptr = self.seq_ptr.wrapping_add(1);
                        if self.loop_stack[0] == 0 {
                            self.loop_stack[0] = cnt;
                        } else {
                            self.loop_stack[1] = cnt;
                        }
                    }
                    0x7d => {
                        let target = read_u16_le(data_seg, arg_pos).unwrap_or(self.seq_ptr);
                        self.seq_ptr = self.seq_ptr.wrapping_add(2);
                        let idx = usize::from(self.loop_stack[1] != 0);
                        self.loop_stack[idx] = self.loop_stack[idx].wrapping_sub(1);
                        if self.loop_stack[idx] != 0 {
                            self.seq_ptr = target;
                        }
                    }
                    0x7e => {
                        let target = read_u16_le(data_seg, arg_pos).unwrap_or(self.seq_ptr);
                        self.seq_ptr = self.seq_ptr.wrapping_add(2);
                        let idx = usize::from(self.loop_stack[1] != 0);
                        if self.loop_stack[idx] == 1 {
                            self.loop_stack[idx] = 0;
                            self.seq_ptr = target;
                        }
                    }
                    0x7f => {
                        let target = read_u16_le(data_seg, arg_pos).unwrap_or(0);
                        if target == 0 {
                            self.active = false;
                            return;
                        }
                        self.seq_ptr = target;
                    }
                    _ => {}
                }
                continue;
            };

            if self.dur_acc == 0 {
                self.dur_acc = u16::from(dur_byte) << 8;
                break;
            }
            let hi = (self.dur_acc >> 8) as u8;
            let lo = (self.dur_acc & 0xff) as u8;
            let (new_hi, carry) = hi.overflowing_add(dur_byte);
            self.dur_acc = (u16::from(new_hi) << 8) | u16::from(lo);
            if carry {
                break;
            }
        }
    }
}

/// Synthesize one discovered 5-byte-table multi-envelope PSG track into a 16-bit stereo 24 kHz WAV.
pub fn render_banked_5byte_track_wav(
    rom: &[u8],
    disc: &Banked5ByteDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let drv_end = disc
        .driver_seg_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let drv_seg = rom
        .get(disc.driver_seg_offset..drv_end)
        .ok_or_else(|| Error::Malformed("5-byte-table PSG driver segment out of bounds".into()))?;
    let data_file_off = linear_seg_to_file_offset(rom.len(), song.data_segment)
        .ok_or_else(|| Error::Malformed("5-byte-table PSG data segment out of bounds".into()))?;
    let data_end = data_file_off.saturating_add(0x10000).min(rom.len());
    let data_seg = &rom[data_file_off..data_end];

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.push_waves(0);
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x8e, 0x18);
    for ch in 0..4u8 {
        sink.write_port(0, 0x88 + ch, 0);
        sink.write_pitch(0, ch, 0);
    }

    let mut slots: Vec<SlotState> = song
        .slots
        .iter()
        .map(|&(s, v, sp)| SlotState::new(s, v, sp, song.is_sfx))
        .collect();
    let mut bgm_tempo = 0x0100u16;
    let mut last_noise_reg = 0xffu8;

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;
    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        let mut hw_owner: [Option<usize>; 4] = [None; 4];

        for (i, slot) in slots.iter_mut().enumerate() {
            slot.tick(drv_seg, data_seg, disc, &mut bgm_tempo);
            if slot.active && slot.cur_note < 0x80 && slot.vol_env_val != 0 {
                hw_owner[usize::from(slot.slot_idx & 3)] = Some(i);
            }
        }

        let mut snd_ctrl = 0x0fu8;
        for (hw_ch, owner) in hw_owner.iter().enumerate() {
            let ch_u8 = hw_ch as u8;
            let Some(si) = *owner else {
                sink.write_port(cycle, 0x88 + ch_u8, 0);
                continue;
            };
            let s = &slots[si];
            let env_l = u32::from((s.vol_env_val >> 4) & 0x0f);
            let env_l_adj = if env_l != 0 { env_l + 1 } else { 0 };
            let env_r = u32::from(s.vol_env_val & 0x0f);
            let env_r_adj = if env_r != 0 { env_r + 1 } else { 0 };
            let pan_l = u32::from((s.pan_val >> 4) & 0x0f);
            let pan_r = u32::from(s.pan_val & 0x0f);
            let cv = u32::from(s.cur_vol);
            let l = ((env_l_adj * cv * pan_l) >> 8).min(15) as u8;
            let r = ((env_r_adj * cv * pan_r) >> 8).min(15) as u8;
            sink.write_port(cycle, 0x88 + ch_u8, (l << 4) | r);

            let note = i32::from(s.cur_note) + i32::from(s.arp_env.val as i8);
            let fine = i32::from(s.fine_env.val as i8) + i32::from(s.detune_env.val as i8);
            if s.noise && hw_ch == 3 {
                let off = i32::from(disc.noise_pitch_table)
                    .wrapping_add(note.wrapping_mul(16))
                    .wrapping_add(fine.wrapping_mul(2));
                let raw = read_u16_le(drv_seg, (off as u16) as usize).unwrap_or(0);
                sink.write_pitch(cycle, ch_u8, raw & 0x0fff);
                let nmode = ((raw >> 12) as u8) & 0x07;
                if nmode != last_noise_reg {
                    last_noise_reg = nmode;
                    sink.write_port(cycle, 0x8e, nmode | 0x18);
                }
                snd_ctrl |= 0x80;
            } else {
                let off = i32::from(disc.pitch_table)
                    .wrapping_add(note.wrapping_mul(16))
                    .wrapping_add(fine.wrapping_mul(2));
                let period = read_u16_le(drv_seg, (off as u16) as usize).unwrap_or(0);
                sink.write_pitch(cycle, ch_u8, period);

                let woff =
                    usize::from(disc.wave_table).saturating_add(usize::from(s.wave_env.val) * 16);
                if let Some(wave) = drv_seg.get(woff..woff + 16) {
                    let mut buf = [0u8; 16];
                    buf.copy_from_slice(wave);
                    sink.load_wave(cycle, ch_u8, &buf);
                }
            }
        }
        if snd_ctrl != sink.snd_ctrl {
            sink.write_port(cycle, 0x90, snd_ctrl);
        }

        simulated_ticks = tick + 1;
        if slots.iter().all(|s| !s.active) {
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

    fn build_synthetic_rom() -> Vec<u8> {
        // 128 KiB ROM: seg 0xe000 = 0x00000, seg 0xf000 = 0x10000
        let mut rom = vec![0u8; 0x20000];
        let drv = 0x00000usize;
        let dat = 0x10000usize;

        // Place BGM_LOADER_SIG at e000:0107 + `bf 56 5a 26 8b 01`
        rom[drv + 0x0107..drv + 0x0107 + BGM_LOADER_SIG.len()].copy_from_slice(BGM_LOADER_SIG);
        let p = drv + 0x0107 + BGM_LOADER_SIG.len() + 8;
        rom[p..p + 6].copy_from_slice(&[0xbf, 0x56, 0x5a, 0x26, 0x8b, 0x01]);

        // Pitch table at e000:0bd4 (note 24..36, 16 bytes per note)
        for n in 0..48usize {
            let off = drv + 0x0bd4 + n * 16;
            rom[off..off + 2].copy_from_slice(&(1200u16 + (n as u16) * 15).to_le_bytes());
        }
        // Volume envelope 0 at e000:14d4 -> ptr 0x1500: (r=15, l=15, dur=255)
        rom[drv + 0x14d4..drv + 0x14d6].copy_from_slice(&0x1500u16.to_le_bytes());
        rom[drv + 0x1500..drv + 0x1506].copy_from_slice(&[15, 15, 255, 0xff, 0, 0]);
        // Wave 0 at e000:1f1c: square wave
        rom[drv + 0x1f1c..drv + 0x1f24].fill(0x00);
        rom[drv + 0x1f24..drv + 0x1f2c].fill(0xff);
        // Wave env 0 at e000:271c -> ptr 0x2740: (wave 0, dur 255)
        rom[drv + 0x271c..drv + 0x271e].copy_from_slice(&0x2740u16.to_le_bytes());
        rom[drv + 0x2740..drv + 0x2744].copy_from_slice(&[0, 255, 0xff, 0]);
        // Pan table at e000:2922
        rom[drv + 0x2922..drv + 0x2932].fill(0xcc);
        // Arp/fine/detune env 0 -> ptr to (0, 255, 0x80, 0)
        for tbl in [0x2a50usize, 0x323f, 0x348a] {
            let target = (tbl + 0x20) as u16;
            rom[drv + tbl..drv + tbl + 2].copy_from_slice(&target.to_le_bytes());
            rom[drv + tbl + 0x20..drv + tbl + 0x24].copy_from_slice(&[0, 255, 0x80, 0]);
        }

        // BGM directory at e000:5a56: count=1, entry 1 = (hdr=0x0000, seg=0xf000, prio=0xff)
        rom[drv + 0x5a56..drv + 0x5a5b].copy_from_slice(&[1, 0, 0, 0, 0]);
        rom[drv + 0x5a5b..drv + 0x5a60].copy_from_slice(&[0x00, 0x00, 0x00, 0xf0, 0xff]);

        // BGM 0 header at f000:0000: slot 0 vol=13 seq=0x0020
        rom[dat..dat + 3].copy_from_slice(&[13, 0x20, 0x00]);
        // Sequence at f000:0020: vol_env 0, wave_env 0, note 24 dur 16, note 28 dur 16, end
        rom[dat + 0x20..dat + 0x2b]
            .copy_from_slice(&[0x53, 0, 0x54, 0, 24, 16, 28, 16, 0x7f, 0, 0]);
        rom
    }

    #[test]
    fn discover_and_render_synthetic_banked_5byte() {
        let rom = build_synthetic_rom();
        let disc = discover_banked_5byte_psg(&rom).expect("should discover driver");
        assert_eq!(disc.songs.len(), 1);
        let tracks = disc.to_discovered_tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].offset, 0x10000);
        let wav = render_banked_5byte_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let (chunks, _) = wav[44..].as_chunks::<2>();
        let peak = chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "rendered WAV should be audible, peak={peak}");
    }

    #[test]
    fn to_discovered_tracks_returns_full_rom_file_offset() {
        let mut rom = build_synthetic_rom();
        let drv = 0x00000usize;
        let dat = 0x10000usize;
        // Move BGM 0 header to f000:0120 so both segment base and header offset are non-zero.
        rom[drv + 0x5a5b..drv + 0x5a60].copy_from_slice(&[0x20, 0x01, 0x00, 0xf0, 0xff]);
        rom[dat + 0x0120..dat + 0x0123].copy_from_slice(&[13, 0x20, 0x00]);

        let disc = discover_banked_5byte_psg(&rom).expect("should discover driver");
        let tracks = disc.to_discovered_tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].offset, 0x10120);
        assert_eq!(disc.songs[0].header_offset, 0x0120);
        assert_eq!(disc.songs[0].file_offset, 0x10120);
    }
}
