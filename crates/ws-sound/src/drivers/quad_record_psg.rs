//! 4-channel fixed-record PSG + Ch2 nibble-PCM sound driver discovery and bounded synthesizer.
//!
//! Architecture:
//! - Single 64 KiB resident segment containing driver code, pitch table, 16-byte song records,
//!   sequence streams, and packed 4-bit nibble PCM samples for hardware Channel 2 voice mode.
//! - Song table holds 16-byte records (`4 channels * (seq_ptr: u16, tempo: u8, pad: u8)`).
//! - Slots 0, 1, 2 drive hardware PSG Channels 1, 3, 4 (ports `0x80`/`0x88`, `0x84`/`0x8a`,
//!   `0x86`/`0x8b`); Slot 3 drives hardware Channel 2 nibble-PCM voice (`0x89`/`0x94`).

#![forbid(unsafe_code)]

use crate::drivers::common::{
    find_subslice, read_u16_le, vblank_max_ticks, PsgEventSink, DEFAULT_SQUARE_WAVE,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Maximum song records scanned from the 16-byte BGM table.
const MAX_SONGS: usize = 64;
/// Maximum sequence opcodes processed per channel per VBlank tick.
const MAX_OPS_PER_TICK: usize = 256;
/// Trailing silence ticks after all channels finish.
const SILENCE_TAIL_TICKS: usize = 15;
/// Cycles per Ch2 nibble-PCM step (2 HBlanks = 512 CPU cycles = 6 kHz).
const PCM_STEP_CYCLES: u64 = 512;

/// Signature in the BGM song loader:
/// `mov al, cl; shl al, 4; mov cl, al; mov si, <song_table>; add si, cx; mov bx, cs:[si]`
const LOADER_SIG_PREFIX: &[u8] = &[0x8a, 0xc1, 0xc0, 0xe0, 0x04, 0x8a, 0xc8, 0xbe];
const LOADER_SIG_SUFFIX: &[u8] = &[0x03, 0xf1, 0x2e, 0x8b, 0x1c];

/// Signature in the pitch lookup path:
/// `mov bl, cs:[si]; xor bh, bh; add bx, bx; mov dx, <pitch_table>; add bx, dx; cmp ch, 0`
const PITCH_SIG_PREFIX: &[u8] = &[0x2e, 0x8a, 0x1c, 0x32, 0xff, 0x03, 0xdb, 0xba];
const PITCH_SIG_SUFFIX: &[u8] = &[0x03, 0xda, 0x80, 0xfd, 0x00];

/// Signature in the Ch2 voice ISR (`mov al, cs:[bx + pcm_base]; cmp al, 0x70`).
const PCM_ISR_SIG: &[u8] = &[0xd1, 0xe8, 0x8b, 0xd8, 0x2e, 0x8a, 0x87];

/// One 4-channel song record.
#[derive(Debug, Clone)]
pub struct QuadRecordSong {
    pub song_id: u16,
    pub table_offset: u16,
    pub channels: [(u16, u8); 4], // (seq_ptr, tempo_reload)
}

/// Complete discovery result for the 4-channel fixed-record PSG+PCM driver.
#[derive(Debug, Clone)]
pub struct QuadRecordDiscovery {
    pub segment_file_offset: usize,
    pub song_table: u16,
    pub pitch_table: u16,
    pub pcm_base: u16,
    pub wave_data: [u8; 64],
    pub songs: Vec<QuadRecordSong>,
}

impl QuadRecordDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, song)| {
                let mut channels = Vec::new();
                if song.channels[0].0 != 0 {
                    channels.push(0);
                }
                if song.channels[1].0 != 0 {
                    channels.push(2);
                }
                if song.channels[2].0 != 0 {
                    channels.push(3);
                }
                if song.channels[3].0 != 0 {
                    channels.push(1);
                }
                channels.sort_unstable();
                DiscoveredTrack {
                    index: idx,
                    name: format!("BGM {:02}", idx + 1),
                    offset: self
                        .segment_file_offset
                        .saturating_add(usize::from(song.channels[0].0)),
                    first_track: song.song_id,
                    track_count: channels.len() as u16,
                    channels,
                    estimated_seconds: 30.0,
                    kind: "bgm".to_owned(),
                }
            })
            .collect()
    }
}

/// True when a sequence stream stops (`0xFF`) immediately without playing any note or PCM trigger.
fn is_immediate_stop_stub(seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off);
    for _ in 0..8 {
        let Some(&b) = seg.get(pos) else {
            return true;
        };
        match b {
            0x80 | 0xf0 | 0xf1 | 0xf4 => pos = pos.saturating_add(1),
            0xf2 | 0xf5 | 0xf6 | 0xf9 => pos = pos.saturating_add(2),
            0xf3 => pos = pos.saturating_add(4),
            0xff => return true,
            _ => return false,
        }
    }
    false
}

/// Scan 16-byte song records starting at `song_table`.
fn scan_songs(seg: &[u8], song_table: u16) -> Vec<QuadRecordSong> {
    let base = usize::from(song_table);
    let mut songs = Vec::new();
    for idx in 0..MAX_SONGS {
        let off = base.saturating_add(idx * 16);
        if off.saturating_add(16) > seg.len() {
            break;
        }
        let mut channels = [(0u16, 0u8); 4];
        let mut valid = true;
        for (c, slot) in channels.iter_mut().enumerate() {
            let co = off + c * 4;
            let ptr = read_u16_le(seg, co).unwrap_or(0);
            let tempo = seg[co + 2];
            let pad = seg[co + 3];
            if ptr < 0x1000 || usize::from(ptr) >= seg.len() || (tempo & 0x80) == 0 || pad != 0 {
                valid = false;
                break;
            }
            *slot = (ptr, tempo);
        }
        if !valid {
            break;
        }
        if channels
            .iter()
            .all(|&(ptr, _)| is_immediate_stop_stub(seg, ptr))
        {
            continue;
        }
        songs.push(QuadRecordSong {
            song_id: idx as u16,
            table_offset: (off as u16),
            channels,
        });
    }
    songs
}

/// Discover the 4-channel fixed-record PSG+PCM driver in `rom`.
pub fn discover_quad_record_psg(rom: &[u8]) -> Result<QuadRecordDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for 4-channel fixed-record PSG".into(),
        ));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], LOADER_SIG_PREFIX) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        let after_ptr = match_pos + LOADER_SIG_PREFIX.len() + 2;
        if rom.get(after_ptr..after_ptr + LOADER_SIG_SUFFIX.len()) != Some(LOADER_SIG_SUFFIX) {
            continue;
        }
        let Some(song_table) = read_u16_le(rom, match_pos + LOADER_SIG_PREFIX.len()) else {
            continue;
        };

        let seg_off = match_pos & !0xffffusize;
        let seg_end = seg_off.saturating_add(0x10000).min(rom.len());
        let seg = &rom[seg_off..seg_end];

        // Locate pitch_table in same segment
        let mut p_from = 0usize;
        let mut pitch_table = None;
        while p_from < seg.len() {
            let Some(pr) = find_subslice(&seg[p_from..], PITCH_SIG_PREFIX) else {
                break;
            };
            let pm = p_from + pr;
            p_from = pm + 1;
            let suf_pos = pm + PITCH_SIG_PREFIX.len() + 2;
            if seg.get(suf_pos..suf_pos + PITCH_SIG_SUFFIX.len()) == Some(PITCH_SIG_SUFFIX) {
                pitch_table = read_u16_le(seg, pm + PITCH_SIG_PREFIX.len());
                break;
            }
        }
        let Some(pitch_table) = pitch_table else {
            continue;
        };

        // Locate optional PCM base table in ISR
        let pcm_base = find_subslice(seg, PCM_ISR_SIG)
            .and_then(|p| read_u16_le(seg, p + PCM_ISR_SIG.len()))
            .unwrap_or(0xa062);

        // Extract 64-byte wave table if present, else default square wave
        let mut wave_data = [0u8; 64];
        for ch in 0..4 {
            wave_data[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
        // Init copies 32 words from `0x018d` after `SND_OUTPUT = 9` (`b0 09 e6 91`)
        if let Some(init_p) = find_subslice(seg, &[0xb0, 0x09, 0xe6, 0x91]) {
            let win = &seg[init_p..init_p.saturating_add(24).min(seg.len())];
            if let Some(wsrc) = win.windows(4).find_map(|w| {
                if w[0] == 0xbe {
                    Some(u16::from_le_bytes([w[1], w[2]]))
                } else {
                    None
                }
            }) {
                if let Some(src) = seg.get(usize::from(wsrc)..usize::from(wsrc) + 64) {
                    wave_data.copy_from_slice(src);
                }
            }
        }

        let songs = scan_songs(seg, song_table);
        if songs.is_empty() {
            continue;
        }

        return Ok(QuadRecordDiscovery {
            segment_file_offset: seg_off,
            song_table,
            pitch_table,
            pcm_base,
            wave_data,
            songs,
        });
    }

    Err(Error::Malformed(
        "4-channel fixed-record PSG driver not found".into(),
    ))
}

#[derive(Clone)]
struct ChanState {
    active: bool,
    slot_idx: u8, // 0->Ch1, 1->Ch3, 2->Ch4, 3->Ch2 PCM
    seq_ptr: u16,
    note_mode: u8,    // di[2]: 0 = 2-byte note, 1 = 1-byte table note
    tempo_reload: u8, // di[3]
    tempo_cnt: u8,    // di[4]
    dur_cnt: u8,      // di[5]
    vol: u8,          // 0..15 + bit7 mute flag
    loop1_addr: u16,
    loop1_cnt: u8,
    loop2_addr: u16,
    loop2_cnt: u8,
}

impl ChanState {
    fn new(slot_idx: u8, seq_ptr: u16, tempo_reload: u8) -> Self {
        Self {
            active: true,
            slot_idx,
            seq_ptr,
            note_mode: 1,
            tempo_reload,
            tempo_cnt: 0x80,
            dur_cnt: 0x80,
            vol: 0x0c,
            loop1_addr: seq_ptr,
            loop1_cnt: 0,
            loop2_addr: seq_ptr,
            loop2_cnt: 0,
        }
    }

    fn vol_port(&self) -> u8 {
        match self.slot_idx {
            0 => 0x88,
            1 => 0x8a,
            2 => 0x8b,
            _ => 0x89,
        }
    }

    fn hw_ch(&self) -> u8 {
        match self.slot_idx {
            0 => 0,
            1 => 2,
            2 => 3,
            _ => 1,
        }
    }
}

struct VoiceState {
    active: bool,
    pos: u16,
    pcm_base: u16,
}

impl VoiceState {
    fn new(pcm_base: u16) -> Self {
        Self {
            active: false,
            pos: 0,
            pcm_base,
        }
    }

    fn emit_tick_pcm(&mut self, seg: &[u8], sink: &mut PsgEventSink, tick_cycle: u64) {
        if !self.active {
            return;
        }
        let steps = (DEFAULT_CYCLES_PER_TICK / PCM_STEP_CYCLES) as usize;
        for step in 0..steps {
            if sink.is_full() {
                break;
            }
            let cyc = tick_cycle.saturating_add((step as u64).saturating_mul(PCM_STEP_CYCLES));
            let byte_off = usize::from(self.pcm_base).saturating_add(usize::from(self.pos >> 1));
            let Some(&b) = seg.get(byte_off) else {
                self.active = false;
                sink.write_port(cyc, 0x94, 0);
                break;
            };
            if b == 0x70 {
                self.active = false;
                sink.write_port(cyc, 0x94, 0);
                break;
            }
            let sample = if (self.pos & 1) == 0 {
                (b >> 4) | (b & 0xf0)
            } else {
                (b << 4) | (b & 0x0f)
            };
            sink.write_port(cyc, 0x89, sample);
            self.pos = self.pos.wrapping_add(1) & 0x3fff;
        }
    }
}

fn tick_channel(
    ch: &mut ChanState,
    voice: &mut VoiceState,
    seg: &[u8],
    pitch_table: u16,
    sink: &mut PsgEventSink,
    cycle: u64,
) {
    if !ch.active {
        return;
    }

    for _ in 0..MAX_OPS_PER_TICK {
        if !ch.active || sink.is_full() {
            break;
        }
        // Consume duration prefix bytes (0x80 = NOP, 0x81..0xBF = set dur_cnt)
        let mut prefix_ops = 0usize;
        while prefix_ops < 32 {
            prefix_ops += 1;
            let Some(&b) = seg.get(usize::from(ch.seq_ptr)) else {
                ch.active = false;
                return;
            };
            if b == 0x80 {
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            } else if (b & 0xc0) == 0x80 {
                ch.dur_cnt = (b & 0x3f) | 0x80;
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            } else {
                break;
            }
        }

        // Tempo divider countdown
        ch.tempo_cnt = ch.tempo_cnt.wrapping_sub(1);
        if ch.tempo_cnt >= 0x80 {
            return;
        }
        ch.tempo_cnt = ch.tempo_reload;

        // Note duration countdown
        if ch.dur_cnt > 0x81 {
            ch.dur_cnt = ch.dur_cnt.wrapping_sub(1);
            if ch.slot_idx == 3 && ch.dur_cnt <= 0x81 {
                voice.active = false;
                sink.write_port(cycle, 0x94, 0);
            }
            return;
        }

        let pos = usize::from(ch.seq_ptr);
        let Some(&b) = seg.get(pos) else {
            ch.active = false;
            return;
        };

        if b < 0xf0 {
            // Note or PCM trigger
            if ch.slot_idx == 3 {
                voice.pos = u16::from(b) << 6;
                voice.active = true;
                sink.write_port(cycle, 0x94, 0x0f);
                ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
            } else if ch.note_mode == 0 {
                ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
                ch.vol &= 0x7f;
                let v = ch.vol & 0x0f;
                sink.write_port(cycle, ch.vol_port(), (v << 4) | v);
            } else {
                let poff = usize::from(pitch_table).saturating_add(usize::from(b) * 2);
                let period = read_u16_le(seg, poff).unwrap_or(0);
                sink.write_pitch(cycle, ch.hw_ch(), period);
                ch.vol &= 0x7f;
                let v = ch.vol & 0x0f;
                sink.write_port(cycle, ch.vol_port(), (v << 4) | v);
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            }
            return;
        }

        // Control commands 0xF0..0xFF
        match b {
            0xf0 if ch.slot_idx < 3 => {
                ch.note_mode = 0;
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            }
            0xf1 if ch.slot_idx < 3 => {
                ch.note_mode = 1;
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            }
            0xf2 if ch.slot_idx < 3 => {
                let arg = seg.get(pos + 1).copied().unwrap_or(0x0c);
                ch.vol = (ch.vol & 0x80) | (arg & 0x7f);
                if (ch.vol & 0x80) == 0 {
                    let v = ch.vol & 0x0f;
                    sink.write_port(cycle, ch.vol_port(), (v << 4) | v);
                }
                ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
            }
            0xf3 if ch.slot_idx < 3 => {
                ch.seq_ptr = ch.seq_ptr.wrapping_add(4);
            }
            0xf4 if ch.slot_idx < 3 => {
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            }
            0xf5 if ch.slot_idx == 3 => {
                sink.write_port(cycle, 0x94, 0x0f);
                ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
            }
            0xf6 if ch.slot_idx == 3 => {
                ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
            }
            0xf7 if ch.slot_idx == 3 => {
                let sample_id = seg.get(pos + 1).copied().unwrap_or(0);
                voice.pos = u16::from(sample_id) << 6;
                voice.active = false;
                sink.write_port(cycle, 0x94, 0);
                ch.seq_ptr = ch.seq_ptr.wrapping_add(3);
            }
            0xf8 => {
                voice.active = true;
                sink.write_port(cycle, 0x94, 0x0f);
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
            }
            0xf9 => {
                if ch.slot_idx == 3 {
                    ch.note_mode = seg.get(pos + 1).copied().unwrap_or(0);
                    ch.seq_ptr = ch.seq_ptr.wrapping_add(2);
                } else {
                    ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
                }
            }
            0xfa => {
                ch.loop1_addr = ch.seq_ptr.wrapping_add(2);
                ch.loop1_cnt = seg.get(pos + 1).copied().unwrap_or(0);
                ch.seq_ptr = ch.loop1_addr;
            }
            0xfb => {
                if ch.loop1_cnt == 0 {
                    ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
                } else {
                    ch.loop1_cnt = ch.loop1_cnt.wrapping_sub(1);
                    ch.seq_ptr = ch.loop1_addr;
                }
            }
            0xfc => {
                ch.loop2_addr = ch.seq_ptr.wrapping_add(2);
                ch.loop2_cnt = seg.get(pos + 1).copied().unwrap_or(0);
                ch.seq_ptr = ch.loop2_addr;
            }
            0xfd => {
                if ch.loop2_cnt == 0 {
                    ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
                } else {
                    ch.loop2_cnt = ch.loop2_cnt.wrapping_sub(1);
                    ch.seq_ptr = ch.loop2_addr;
                }
            }
            0xfe => {
                // Rest / mute
                if ch.slot_idx < 3 {
                    ch.vol |= 0x80;
                    sink.write_port(cycle, ch.vol_port(), 0);
                } else {
                    voice.active = false;
                    sink.write_port(cycle, 0x94, 0);
                }
                ch.seq_ptr = ch.seq_ptr.wrapping_add(1);
                return;
            }
            0xff => {
                // End of track
                if ch.slot_idx < 3 {
                    sink.write_port(cycle, ch.vol_port(), 0);
                } else {
                    voice.active = false;
                    sink.write_port(cycle, 0x94, 0);
                }
                ch.active = false;
                return;
            }
            _ => {
                ch.active = false;
                return;
            }
        }
        ch.tempo_cnt = 0x80;
        ch.dur_cnt = 0x80;
    }
}

/// Synthesize one discovered 4-channel fixed-record PSG+PCM track into a 16-bit stereo 24 kHz WAV.
pub fn render_quad_record_track_wav(
    rom: &[u8],
    disc: &QuadRecordDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let seg_end = disc
        .segment_file_offset
        .saturating_add(0x10000)
        .min(rom.len());
    let seg = rom.get(disc.segment_file_offset..seg_end).ok_or_else(|| {
        Error::Malformed("4-channel fixed-record PSG segment out of bounds".into())
    })?;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut sink = PsgEventSink::new();
    sink.wave_ram.copy_from_slice(&disc.wave_data);
    sink.push_waves(0);
    // Enable Ch1..Ch4 + Ch2 voice mode (0x2f), output stereo (0x0f), voice volume full (0x0f)
    sink.write_port(0, 0x90, 0x2f);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x94, 0x00);
    for port in 0x88..=0x8bu8 {
        sink.write_port(0, port, 0);
    }

    let mut chans = [
        ChanState::new(0, song.channels[0].0, song.channels[0].1),
        ChanState::new(1, song.channels[1].0, song.channels[1].1),
        ChanState::new(2, song.channels[2].0, song.channels[2].1),
        ChanState::new(3, song.channels[3].0, song.channels[3].1),
    ];
    let mut voice = VoiceState::new(disc.pcm_base);

    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0usize;
    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        for ch in &mut chans {
            tick_channel(ch, &mut voice, seg, disc.pitch_table, &mut sink, cycle);
        }
        voice.emit_tick_pcm(seg, &mut sink, cycle);
        simulated_ticks = tick + 1;
        if chans.iter().all(|c| !c.active) && !voice.active {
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
        let mut rom = vec![0u8; 0x10000];
        // Loader signature at 0x6266 -> song_table = 0x62f0
        let mut p = 0x6266;
        rom[p..p + LOADER_SIG_PREFIX.len()].copy_from_slice(LOADER_SIG_PREFIX);
        p += LOADER_SIG_PREFIX.len();
        rom[p..p + 2].copy_from_slice(&0x62f0u16.to_le_bytes());
        p += 2;
        rom[p..p + LOADER_SIG_SUFFIX.len()].copy_from_slice(LOADER_SIG_SUFFIX);

        // Pitch signature at 0x66fa -> pitch_table = 0x679b
        let mut q = 0x66fa;
        rom[q..q + PITCH_SIG_PREFIX.len()].copy_from_slice(PITCH_SIG_PREFIX);
        q += PITCH_SIG_PREFIX.len();
        rom[q..q + 2].copy_from_slice(&0x679bu16.to_le_bytes());
        q += 2;
        rom[q..q + PITCH_SIG_SUFFIX.len()].copy_from_slice(PITCH_SIG_SUFFIX);

        // Pitch table entries for notes 0x20, 0x24
        rom[0x679b + 0x20 * 2..0x679b + 0x20 * 2 + 2].copy_from_slice(&1700u16.to_le_bytes());
        rom[0x679b + 0x24 * 2..0x679b + 0x24 * 2 + 2].copy_from_slice(&1800u16.to_le_bytes());

        // Song 0 at 0x62f0: 4 channels
        let seqs: [(u16, u8); 4] = [
            (0x7000, 0x82),
            (0x7020, 0x82),
            (0x7020, 0x82),
            (0x7020, 0x82),
        ];
        for (i, &(ptr, tempo)) in seqs.iter().enumerate() {
            let off = 0x62f0 + i * 4;
            rom[off..off + 2].copy_from_slice(&ptr.to_le_bytes());
            rom[off + 2] = tempo;
            rom[off + 3] = 0;
        }
        // Ch0 sequence at 0x7000
        rom[0x7000..0x700b].copy_from_slice(&[
            0x80, 0xf1, 0xf2, 0x0c, 0x84, 0x20, 0x84, 0x24, 0xfe, 0x82, 0xff,
        ]);
        // Idle sequence at 0x7020
        rom[0x7020] = 0xff;
        rom
    }

    #[test]
    fn discover_and_render_synthetic_quad_record() {
        let rom = build_synthetic_rom();
        let disc = discover_quad_record_psg(&rom).expect("should discover driver");
        assert_eq!(disc.songs.len(), 1);
        let wav = render_quad_record_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let (chunks, _) = wav[44..].as_chunks::<2>();
        let peak = chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "rendered WAV should be audible, peak={peak}");
    }
}
