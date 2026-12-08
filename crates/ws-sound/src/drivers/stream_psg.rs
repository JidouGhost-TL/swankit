//! Wavetable-stream 4-channel PSG + Ch2 PCM sound driver.
//!
//! Architecture:
//! - 4-channel 2-byte-cell VBlank sequencer where:
//!   - Channels 1, 3, and 4 stream 16-byte 4-bit wavetable frames from banked
//!     ROM samples (3 frames per VBlank, rotating `SND_WAVE_BASE` every 64
//!     scanlines) at pitches from a CS-resident `u16` pitch table.
//!   - Channel 2 plays banked ROM RLE 8-bit PCM (`header >> 4 == 0`) or 4-bit
//!     DPCM (`header >> 4 == 1`) samples via Ch2 Voice mode (`port 0x89`) with a
//!     variable HBlank phase accumulator (`acc += rate; if acc >= 160 { emit }`).
//! - Cell encoding `(op: u8, arg: u8)`:
//!   - `0xFD`: select sample ID from `inst_tbl[arg]` (even byte offset).
//!   - `0xFC` (Ch2): set Ch2 rest-stop mode (`arg`).
//!   - `0xFE`: rest for `dur_tbl[arg] - cmd_penalty` ticks.
//!   - `0xFF`: end of channel.
//!   - Other: trigger note (`pitch_tbl[op]` on Ch1/3/4, `rate = op` on Ch2) for
//!     `dur_tbl[arg] - cmd_penalty` ticks.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Sample-directory lookup signature in sequencer:
/// `mov ax, <dir_seg>; mov ds, ax; mov ax, es:[0x0bac]; mov bx, 0; add bx, ax; shl ax, 1; add bx, ax; mov ax, [bx]`.
const DIR_REF_PREFIX: [u8; 1] = [0xb8];
const DIR_REF_TAIL: [u8; 17] = [
    0x8e, 0xd8, 0x26, 0xa1, 0xac, 0x0b, 0xbb, 0x00, 0x00, 0x03, 0xd8, 0xd1, 0xe0, 0x03, 0xd8, 0x8b,
    0x07,
];

/// 28-byte song-init prefix setting all 4 channel tick counters (`0x0c47..=0x0c4d`) to `1`.
const SONG_INIT_PREFIX: [u8; 28] = [
    0x26, 0xc7, 0x06, 0x47, 0x0c, 0x01, 0x00, 0x26, 0xc7, 0x06, 0x49, 0x0c, 0x01, 0x00, 0x26, 0xc7,
    0x06, 0x4b, 0x0c, 0x01, 0x00, 0x26, 0xc7, 0x06, 0x4d, 0x0c, 0x01, 0x00,
];

/// Scanlines per WonderSwan VBlank frame.
const SCANLINES_PER_VBLANK: u64 = 159;
/// CPU cycles per scanline.
const CYCLES_PER_SCANLINE: u64 = 256;
/// Scanlines between wavetable bank rotations.
const WAVE_ROTATE_SCANLINES: u64 = 64;
/// Maximum sequencer commands processed per channel per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum discovered songs.
const MAX_SONGS: usize = 32;
/// Silence tail in VBlank ticks after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered 4-channel sequenced song in a wavetable-stream PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPsgSong {
    pub index: usize,
    pub init_offset: usize,
    /// Per-channel stream offsets within CS (`[ch0, ch1, ch2, ch3]`).
    pub channels: [u16; 4],
}

/// Complete discovery result for a wavetable-stream PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPsgDiscovery {
    pub segment_file_offset: usize,
    pub data_segment: u16,
    pub dir_file_offset: usize,
    pub len_tbl_cs: u16,
    pub inst_tbl_cs: u16,
    pub dur_tbl_cs: u16,
    pub pitch_tbl_cs: u16,
    pub songs: Vec<StreamPsgSong>,
}

impl StreamPsgDiscovery {
    /// Convert discovered songs into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.songs
            .iter()
            .enumerate()
            .map(|(idx, s)| DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: s.init_offset,
                first_track: s.index as u16,
                track_count: 4,
                channels: vec![0, 1, 2, 3],
                estimated_seconds: 30.0,
                kind: "bgm".to_owned(),
            })
            .collect()
    }
}

/// Discover a wavetable-stream 4-channel PSG + Ch2 PCM driver in `rom`.
pub fn discover_stream_psg(rom: &[u8]) -> Option<StreamPsgDiscovery> {
    if rom.len() < 0x10000 {
        return None;
    }

    let mut search = 0usize;
    while let Some(rel) = find_subslice(&rom[search..], &DIR_REF_TAIL) {
        let tail_pos = search + rel;
        search = tail_pos + 1;
        if tail_pos < 3 || tail_pos + 40 > rom.len() {
            continue;
        }
        let pos = tail_pos - 3;
        if rom[pos] != DIR_REF_PREFIX[0] {
            continue;
        }

        let dir_seg = read_u16_le(rom, pos + 1)?;
        let Some(dir_file_offset) = linear_seg_to_file_offset(rom.len(), dir_seg) else {
            continue;
        };

        // Extract length table offset (`mov bx, <len_tbl>` after `out 0xc2, al`).
        let mut len_tbl_cs = 0xefb6u16;
        if let Some(lrel) = find_subslice(&rom[tail_pos..tail_pos + 40], &[0xe6, 0xc2, 0xbb]) {
            if let Some(v) = read_u16_le(rom, tail_pos + lrel + 3) {
                len_tbl_cs = v;
            }
        }

        // CS segment containing the sequencer.
        let cs_file_offset = pos & !0xffff;
        let cs_end = cs_file_offset.saturating_add(0x10000).min(rom.len());
        let cs = &rom[cs_file_offset..cs_end];

        // Extract inst_tbl, dur_tbl, pitch_tbl from instructions shortly before `pos`.
        let pre_start = pos.saturating_sub(0x98);
        let pre = &rom[pre_start..pos];
        let mut inst_tbl_cs = 0x6053u16;
        let mut dur_tbl_cs = 0x607fu16;
        let mut pitch_tbl_cs = 0x6099u16;

        // `xor ah, ah; mov bx, <tbl>; add bx, ax` (`32 e4 bb <u16> 03 d8`)
        let mut tbl_hits = Vec::new();
        let mut p_scan = 0usize;
        while let Some(r) = find_subslice(&pre[p_scan..], &[0x32, 0xe4, 0xbb]) {
            let at = p_scan + r;
            p_scan = at + 1;
            if at + 7 <= pre.len() && pre[at + 5..at + 7] == [0x03, 0xd8] {
                if let Some(v) = read_u16_le(pre, at + 3) {
                    tbl_hits.push(v);
                }
            }
        }
        if tbl_hits.len() >= 3 {
            inst_tbl_cs = tbl_hits[0];
            dur_tbl_cs = tbl_hits[1];
            pitch_tbl_cs = tbl_hits[2];
        }

        // Scan CS for all song init blocks (`SONG_INIT_PREFIX` + 4 `mov bx, <ptr>; mov es:[..], bx`).
        let mut songs = Vec::new();
        let mut s_scan = 0usize;
        while songs.len() < MAX_SONGS {
            let Some(s_rel) = find_subslice(&cs[s_scan..], &SONG_INIT_PREFIX) else {
                break;
            };
            let at = s_scan + s_rel;
            s_scan = at + 1;
            let p_base = at + SONG_INIT_PREFIX.len();
            if p_base + 32 > cs.len() {
                continue;
            }
            let expected_ram = [0x3fu8, 0x41, 0x43, 0x45];
            let mut ch_ptrs = [0u16; 4];
            let mut valid = true;
            for c in 0..4 {
                let off = p_base + c * 8;
                if cs[off] != 0xbb
                    || cs[off + 3..off + 6] != [0x26, 0x89, 0x1e]
                    || cs[off + 6] != expected_ram[c]
                    || cs[off + 7] != 0x0c
                {
                    valid = false;
                    break;
                }
                let ptr = read_u16_le(cs, off + 1)?;
                if usize::from(ptr) + 2 > cs.len() {
                    valid = false;
                    break;
                }
                ch_ptrs[c] = ptr;
            }
            if !valid {
                continue;
            }
            // Filter out immediate-stop stubs where all 4 channels start with 0xFF.
            if ch_ptrs
                .iter()
                .all(|&ptr| cs.get(usize::from(ptr)).copied().unwrap_or(0xff) == 0xff)
            {
                continue;
            }
            songs.push(StreamPsgSong {
                index: songs.len(),
                init_offset: cs_file_offset.saturating_add(at),
                channels: ch_ptrs,
            });
        }

        if songs.is_empty() {
            continue;
        }

        let from_end = rom.len().saturating_sub(cs_file_offset);
        let data_segment = if from_end <= 0x10_0000 {
            ((0x10_0000usize - from_end) >> 4) as u16
        } else {
            0x4000
        };

        return Some(StreamPsgDiscovery {
            segment_file_offset: cs_file_offset,
            data_segment,
            dir_file_offset,
            len_tbl_cs,
            inst_tbl_cs,
            dur_tbl_cs,
            pitch_tbl_cs,
            songs,
        });
    }

    None
}

fn resolve_sample<'a>(
    rom: &'a [u8],
    cs: &[u8],
    disc: &StreamPsgDiscovery,
    sample_id: u16,
) -> Option<&'a [u8]> {
    let bank_count = rom.len() / 0x10000;
    if bank_count == 0 {
        return None;
    }
    let dir_pos = disc
        .dir_file_offset
        .checked_add(usize::from(sample_id).checked_mul(3)?)?;
    let ptr = read_u16_le(rom, dir_pos)?;
    let bank = *rom.get(dir_pos + 2)?;
    let len_pos =
        usize::from(disc.len_tbl_cs).checked_add(usize::from(sample_id).checked_mul(2)?)?;
    let len = usize::from(read_u16_le(cs, len_pos)?);
    if len == 0 {
        return None;
    }
    let file_pos = (usize::from(bank) % bank_count)
        .checked_mul(0x10000)?
        .checked_add(usize::from(ptr))?;
    let end = file_pos.saturating_add(len).min(rom.len());
    rom.get(file_pos..end)
}

#[derive(Default, Clone)]
struct WaveStreamCh {
    active: bool,
    pc: u16,
    ticks_left: u16,
    penalty: u16,
    sample_id: u16,
    pitch: u16,
    playing: bool,
    stream_pos: usize,
}

#[derive(Default, Clone)]
struct PcmStreamCh {
    active: bool,
    pc: u16,
    ticks_left: u16,
    penalty: u16,
    sample_id: u16,
    keep_on_rest: bool,
    playing: bool,
    rate: u16,
    acc: u16,
    is_dpcm: bool,
    dpcm_step: u8,
    dpcm_val: u8,
    dpcm_nibble_phase: bool,
    rle_active: bool,
    rle_val: u8,
    rle_count: u8,
    stream_pos: usize,
}

const DPCM_DELTAS: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 0, 1, 2, 3, 4, 5, 6, 7];

/// Synthesize a discovered wavetable-stream PSG song into a 16-bit stereo 24 kHz WAV.
pub fn render_stream_psg_track_wav(
    rom: &[u8],
    disc: &StreamPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let song = disc.songs.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let cs = rom
        .get(
            disc.segment_file_offset
                ..disc
                    .segment_file_offset
                    .saturating_add(0x10000)
                    .min(rom.len()),
        )
        .ok_or_else(|| Error::Malformed("stream-psg code segment out of bounds".into()))?;

    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x2f); // Ch1-4 enabled + Ch2 Voice mode
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x94, 0x0f); // Ch2 Voice full volume
    sink.write_port(0, 0x88, 0x00);
    sink.write_port(0, 0x89, 0x80);
    sink.write_port(0, 0x8a, 0x00);
    sink.write_port(0, 0x8b, 0x00);
    sink.push_waves(0);

    let mut ch0 = WaveStreamCh {
        active: true,
        pc: song.channels[0],
        ticks_left: 1,
        ..WaveStreamCh::default()
    };
    let mut ch1 = PcmStreamCh {
        active: true,
        pc: song.channels[1],
        ticks_left: 1,
        ..PcmStreamCh::default()
    };
    let mut ch2 = WaveStreamCh {
        active: true,
        pc: song.channels[2],
        ticks_left: 1,
        ..WaveStreamCh::default()
    };
    let mut ch3 = WaveStreamCh {
        active: true,
        pc: song.channels[3],
        ticks_left: 1,
        ..WaveStreamCh::default()
    };

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut simulated_ticks = 0usize;
    let mut idle_ticks = 0u32;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        // Step Ch1 (hw 0), Ch3 (hw 2), Ch4 (hw 3) sequencers.
        let wave_chs: [(&mut WaveStreamCh, u8, u8); 3] = [
            (&mut ch0, 0, 0xcc),
            (&mut ch2, 2, 0xdd),
            (&mut ch3, 3, 0x77),
        ];
        for (st, hw_ch, vol) in wave_chs {
            if st.active {
                st.ticks_left = st.ticks_left.saturating_sub(1);
                if st.ticks_left == 0 {
                    let mut cmds = 0usize;
                    while cmds < MAX_COMMANDS_PER_TICK && st.active && st.ticks_left == 0 {
                        cmds += 1;
                        let p = usize::from(st.pc);
                        let (Some(&op), Some(&arg)) = (cs.get(p), cs.get(p + 1)) else {
                            st.active = false;
                            st.playing = false;
                            break;
                        };
                        st.pc = st.pc.wrapping_add(2);
                        match op {
                            0xfd => {
                                let off =
                                    usize::from(disc.inst_tbl_cs).saturating_add(usize::from(arg));
                                st.sample_id = read_u16_le(cs, off).unwrap_or(0);
                                st.penalty = st.penalty.saturating_add(1);
                                st.ticks_left = 1;
                            }
                            0xff => {
                                st.active = false;
                                st.playing = false;
                                sink.write_port(cycle, 0x88 + hw_ch, 0);
                            }
                            0xfe => {
                                let off =
                                    usize::from(disc.dur_tbl_cs).saturating_add(usize::from(arg));
                                let dur = read_u16_le(cs, off).unwrap_or(10);
                                st.ticks_left = dur.saturating_sub(st.penalty).max(1);
                                st.penalty = 0;
                                st.playing = false;
                                sink.write_port(cycle, 0x88 + hw_ch, 0);
                            }
                            _ => {
                                let poff =
                                    usize::from(disc.pitch_tbl_cs).saturating_add(usize::from(op));
                                st.pitch = read_u16_le(cs, poff).unwrap_or(0x655) & 0x07ff;
                                let doff =
                                    usize::from(disc.dur_tbl_cs).saturating_add(usize::from(arg));
                                let dur = read_u16_le(cs, doff).unwrap_or(10);
                                st.ticks_left = dur.saturating_sub(st.penalty).max(1);
                                st.penalty = 0;
                                st.playing = true;
                                st.stream_pos = 1; // skip 1-byte header (0x22)
                                sink.write_port(cycle, 0x88 + hw_ch, vol);
                                sink.write_pitch(cycle, hw_ch, st.pitch);
                            }
                        }
                    }
                }
            }

            // Stream up to 3 wavetable frames (48 bytes) per VBlank if playing.
            if st.playing {
                if let Some(sample) = resolve_sample(rom, cs, disc, st.sample_id) {
                    if st.stream_pos.saturating_add(48) <= sample.len() {
                        for frame in 0..3u64 {
                            let foff = st.stream_pos + (frame as usize) * 16;
                            let mut wave = [0u8; 16];
                            wave.copy_from_slice(&sample[foff..foff + 16]);
                            let fcycle = cycle.saturating_add(
                                frame * WAVE_ROTATE_SCANLINES * CYCLES_PER_SCANLINE,
                            );
                            sink.load_wave(fcycle, hw_ch, &wave);
                        }
                        st.stream_pos += 48;
                    } else {
                        st.playing = false;
                        sink.write_port(cycle, 0x88 + hw_ch, 0);
                    }
                } else {
                    st.playing = false;
                }
            }
        }

        // Step Ch2 (hw 1) PCM sequencer.
        if ch1.active {
            ch1.ticks_left = ch1.ticks_left.saturating_sub(1);
            if ch1.ticks_left == 0 {
                let mut cmds = 0usize;
                while cmds < MAX_COMMANDS_PER_TICK && ch1.active && ch1.ticks_left == 0 {
                    cmds += 1;
                    let p = usize::from(ch1.pc);
                    let (Some(&op), Some(&arg)) = (cs.get(p), cs.get(p + 1)) else {
                        ch1.active = false;
                        ch1.playing = false;
                        break;
                    };
                    ch1.pc = ch1.pc.wrapping_add(2);
                    match op {
                        0xfd => {
                            let off =
                                usize::from(disc.inst_tbl_cs).saturating_add(usize::from(arg));
                            ch1.sample_id = read_u16_le(cs, off).unwrap_or(0);
                            ch1.penalty = ch1.penalty.saturating_add(1);
                            ch1.ticks_left = 1;
                        }
                        0xfc => {
                            ch1.keep_on_rest = arg != 0;
                            ch1.penalty = ch1.penalty.saturating_add(1);
                            ch1.ticks_left = 1;
                        }
                        0xff => {
                            ch1.active = false;
                            ch1.playing = false;
                            sink.write_port(cycle, 0x89, 0x80);
                        }
                        0xfe => {
                            let off = usize::from(disc.dur_tbl_cs).saturating_add(usize::from(arg));
                            let dur = read_u16_le(cs, off).unwrap_or(10);
                            ch1.ticks_left = dur.saturating_sub(ch1.penalty).max(1);
                            ch1.penalty = 0;
                            if !ch1.keep_on_rest {
                                ch1.playing = false;
                                sink.write_port(cycle, 0x89, 0x80);
                            }
                        }
                        _ => {
                            ch1.rate = u16::from(op).max(1);
                            let doff =
                                usize::from(disc.dur_tbl_cs).saturating_add(usize::from(arg));
                            let dur = read_u16_le(cs, doff).unwrap_or(10);
                            ch1.ticks_left = dur.saturating_sub(ch1.penalty).max(1);
                            ch1.penalty = 0;
                            ch1.acc = 0;
                            ch1.rle_active = false;
                            ch1.rle_count = 0;
                            ch1.dpcm_val = 0x80;
                            ch1.dpcm_nibble_phase = false;
                            if let Some(sample) = resolve_sample(rom, cs, disc, ch1.sample_id) {
                                let hdr = sample.first().copied().unwrap_or(0);
                                if (hdr >> 4) == 1 && sample.len() > 2 {
                                    ch1.is_dpcm = true;
                                    ch1.dpcm_step = sample[1];
                                    ch1.stream_pos = 2;
                                } else {
                                    ch1.is_dpcm = false;
                                    ch1.stream_pos = 1;
                                }
                                ch1.playing = true;
                            } else {
                                ch1.playing = false;
                            }
                        }
                    }
                }
            }
        }

        // Stream Ch2 PCM samples across the 159 scanlines of this VBlank.
        if ch1.playing {
            if let Some(sample) = resolve_sample(rom, cs, disc, ch1.sample_id) {
                for sl in 0..SCANLINES_PER_VBLANK {
                    if sink.is_full() || !ch1.playing {
                        break;
                    }
                    ch1.acc = ch1.acc.wrapping_add(ch1.rate);
                    if ch1.acc < 0xa0 {
                        continue;
                    }
                    ch1.acc = ch1.acc.wrapping_sub(0xa0);
                    let sl_cycle = cycle.saturating_add(sl * CYCLES_PER_SCANLINE);

                    if ch1.stream_pos + 3 >= sample.len() {
                        ch1.playing = false;
                        sink.write_port(sl_cycle, 0x89, 0x80);
                        break;
                    }

                    if !ch1.is_dpcm {
                        // RLE 8-bit unsigned PCM
                        if ch1.rle_active {
                            sink.write_port(sl_cycle, 0x89, ch1.rle_val);
                            ch1.rle_count = ch1.rle_count.saturating_sub(1);
                            if ch1.rle_count <= 1 {
                                ch1.rle_active = false;
                            }
                        } else {
                            let b = sample[ch1.stream_pos];
                            if b == 0 {
                                let val = sample[ch1.stream_pos + 1];
                                let cnt = sample[ch1.stream_pos + 2];
                                ch1.stream_pos += 3;
                                ch1.rle_val = val;
                                ch1.rle_count = cnt;
                                ch1.rle_active = cnt > 1;
                                sink.write_port(sl_cycle, 0x89, val);
                            } else {
                                ch1.stream_pos += 1;
                                sink.write_port(sl_cycle, 0x89, b);
                            }
                        }
                    } else {
                        // 4-bit DPCM
                        let raw = sample[ch1.stream_pos];
                        ch1.dpcm_nibble_phase = !ch1.dpcm_nibble_phase;
                        let nib = if ch1.dpcm_nibble_phase {
                            raw & 0x0f
                        } else {
                            ch1.stream_pos += 1;
                            raw >> 4
                        };
                        let delta = ch1.dpcm_step.wrapping_mul(DPCM_DELTAS[usize::from(nib)]);
                        if nib < 8 {
                            if let Some(v) = ch1.dpcm_val.checked_add(delta) {
                                ch1.dpcm_val = v;
                            }
                        } else if let Some(v) = ch1.dpcm_val.checked_sub(delta) {
                            ch1.dpcm_val = v;
                        }
                        sink.write_port(sl_cycle, 0x89, ch1.dpcm_val);
                    }
                }
            } else {
                ch1.playing = false;
            }
        }

        if ch0.active || ch1.active || ch2.active || ch3.active {
            idle_ticks = 0;
        } else {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        }
    }

    // Ensure interleaved wave-rotation and scanline-level Ch2 events are strictly ordered.
    sink.events.sort_by_key(|e| e.cycle);
    let total_cycles = (simulated_ticks as u64)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("stream-psg cycle count overflow".into()))?;
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::common::DEFAULT_SQUARE_WAVE;

    fn build_synthetic_rom() -> Vec<u8> {
        // 128 KB ROM: bank 0 = 0x00000 (code seg 0xE000), bank 1 = 0x10000 (dir seg 0xF000).
        let mut rom = vec![0u8; 0x20000];
        let cs = 0x00000usize;
        let dir = 0x10000usize;

        // Place table references before DIR_REF at cs+0x0500.
        let p = cs + 0x0500;
        // 3x `xor ah,ah; mov bx, <tbl>; add bx, ax`
        rom[p - 0x40..p - 0x3d].copy_from_slice(&[0x32, 0xe4, 0xbb]);
        rom[p - 0x3d..p - 0x3b].copy_from_slice(&0x1000u16.to_le_bytes()); // inst_tbl
        rom[p - 0x3b..p - 0x39].copy_from_slice(&[0x03, 0xd8]);

        rom[p - 0x30..p - 0x2d].copy_from_slice(&[0x32, 0xe4, 0xbb]);
        rom[p - 0x2d..p - 0x2b].copy_from_slice(&0x1020u16.to_le_bytes()); // dur_tbl
        rom[p - 0x2b..p - 0x29].copy_from_slice(&[0x03, 0xd8]);

        rom[p - 0x20..p - 0x1d].copy_from_slice(&[0x32, 0xe4, 0xbb]);
        rom[p - 0x1d..p - 0x1b].copy_from_slice(&0x1040u16.to_le_bytes()); // pitch_tbl
        rom[p - 0x1b..p - 0x19].copy_from_slice(&[0x03, 0xd8]);

        // DIR_REF at p: mov ax, 0xF000; <DIR_REF_TAIL>; ... out 0xc2, al; mov bx, 0x1080
        rom[p] = 0xb8;
        rom[p + 1..p + 3].copy_from_slice(&0xf000u16.to_le_bytes());
        rom[p + 3..p + 20].copy_from_slice(&DIR_REF_TAIL);
        rom[p + 25..p + 28].copy_from_slice(&[0xe6, 0xc2, 0xbb]);
        rom[p + 28..p + 30].copy_from_slice(&0x1080u16.to_le_bytes()); // len_tbl

        // Song init block at cs+0x0200
        let si = cs + 0x0200;
        rom[si..si + 28].copy_from_slice(&SONG_INIT_PREFIX);
        let ch_ptrs = [0x1200u16, 0x1220, 0x1220, 0x1220];
        let ram_lo = [0x3fu8, 0x41, 0x43, 0x45];
        for c in 0..4 {
            let off = si + 28 + c * 8;
            rom[off] = 0xbb;
            rom[off + 1..off + 3].copy_from_slice(&ch_ptrs[c].to_le_bytes());
            rom[off + 3..off + 6].copy_from_slice(&[0x26, 0x89, 0x1e]);
            rom[off + 6] = ram_lo[c];
            rom[off + 7] = 0x0c;
        }

        // Tables in CS: inst 0 -> sample_id 0, dur 0 -> 20 ticks, pitch 0 -> 0x0600
        rom[cs + 0x1000..cs + 0x1002].copy_from_slice(&0u16.to_le_bytes());
        rom[cs + 0x1020..cs + 0x1022].copy_from_slice(&20u16.to_le_bytes());
        rom[cs + 0x1040..cs + 0x1042].copy_from_slice(&0x0600u16.to_le_bytes());
        // Sample 0 length = 1 + 48 * 20 = 961 bytes
        rom[cs + 0x1080..cs + 0x1082].copy_from_slice(&961u16.to_le_bytes());

        // Sample directory at dir+0: ptr=0x2000, bank=1 (file offset 0x12000)
        rom[dir..dir + 2].copy_from_slice(&0x2000u16.to_le_bytes());
        rom[dir + 2] = 0x01;
        rom[dir + 0x2000] = 0x22;
        for f in 0..60 {
            let off = dir + 0x2001 + f * 16;
            rom[off..off + 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }

        // Ch0 stream at 0x1200: select inst 0, note 0 dur 0, end
        rom[cs + 0x1200..cs + 0x1206].copy_from_slice(&[0xfd, 0x00, 0x00, 0x00, 0xff, 0x00]);
        // Empty stream at 0x1220: end
        rom[cs + 0x1220..cs + 0x1222].copy_from_slice(&[0xff, 0x00]);
        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_stream_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_stream_psg(&rom).expect("should discover stream-psg");
        assert_eq!(disc.songs.len(), 1);

        let wav = render_stream_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
        assert!(wav.len() > 44);
        let (pairs, _) = wav[44..].as_chunks::<2>();
        let peak = pairs
            .iter()
            .map(|&b| i16::from_le_bytes(b).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
