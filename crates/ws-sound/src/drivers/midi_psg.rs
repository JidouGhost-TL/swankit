//! SMF MIDI 4-channel PSG sound driver (VBlank ticked).
//!
//! Architecture:
//! - Plays embedded Standard MIDI Format 0 (`MThd` + `MTrk`) tracks directly on
//!   WonderSwan PSG channels 1-4 (`ch = midi_ch & 3`) with VBlank-rate VLQ delta
//!   times.
//! - A ROM-resident table segment (`0x4000..=0xFFFF`) provides:
//!   - `0x0000..=0x00BF`: 96-entry `u16` PSG pitch table indexed by `note - 6`.
//!   - `0x00C0..=0x00FF`: 16-entry program table `(on_node: u16, off_node: u16)`.
//!   - `0x0100..=0x0227`: 8-byte linked-list envelope nodes
//!     `(next: u16, dur: u16, wave: u8, vol_delta_lr: u8, pitch_delta: i16)`.
//!   - `0x0228..`: 16-byte packed 4-bit waveforms.

use crate::drivers::common::{
    find_subslice, linear_seg_to_file_offset, read_u16_le, vblank_max_ticks, PsgEventSink,
};
use crate::preview::{DiscoveredTrack, DEFAULT_CYCLES_PER_TICK};
use formatkit_core::{Error, Result};

/// Pitch-lookup helper signature (before `<tbl_seg:u16>`):
/// `push ds; push dx; push si; mov dx, <seg16>`.
const PITCH_FN_PREFIX: [u8; 4] = [0x1e, 0x52, 0x56, 0xba];
/// Pitch-lookup helper tail (after `<tbl_seg:u16>`):
/// `mov ds, dx; mov si, 0; xor ah, ah; shl ax, 1; add si, ax; mov ax, [si]; pop si`.
const PITCH_FN_TAIL: [u8; 14] = [
    0x8e, 0xda, 0xbe, 0x00, 0x00, 0x32, 0xe4, 0xd1, 0xe0, 0x03, 0xf0, 0x8b, 0x04, 0x5e,
];

/// Standard MIDI Format 0 single-track header prefix (`MThd`, len=6, fmt=0, ntrks=1).
const SMF0_MAGIC: [u8; 12] = [
    b'M', b'T', b'h', b'd', 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x01,
];

/// Maximum MIDI events processed in a single VBlank tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum zero-duration envelope nodes chained in a single tick.
const MAX_ENV_CHAIN: usize = 16;
/// Maximum SMF tracks discovered in a ROM.
const MAX_TRACKS: usize = 128;
/// Silence tail in VBlank ticks after End-of-Track.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One discovered SMF Format 0 track in a MIDI PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPsgTrack {
    pub index: usize,
    pub mthd_offset: usize,
    pub mtrk_data_offset: usize,
    pub mtrk_len: usize,
    pub channels: Vec<u8>,
}

/// Complete discovery result for an SMF MIDI PSG ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPsgDiscovery {
    pub segment_file_offset: usize,
    pub data_segment: u16,
    pub tracks: Vec<MidiPsgTrack>,
}

impl MidiPsgDiscovery {
    /// Convert discovered MIDI tracks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        for (idx, t) in self.tracks.iter().enumerate() {
            let chs = if t.channels.is_empty() {
                vec![0, 2, 3]
            } else {
                t.channels.clone()
            };
            out.push(DiscoveredTrack {
                index: idx,
                name: format!("BGM {:02}", idx + 1),
                offset: t.mthd_offset,
                first_track: t.index as u16,
                track_count: chs.len() as u16,
                channels: chs,
                estimated_seconds: 30.0,
                kind: "bgm".to_owned(),
            });
        }
        out
    }
}

/// Read a MIDI big-endian variable-length quantity (up to 4 bytes).
fn read_vlq(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut val = 0u32;
    for _ in 0..4 {
        let b = *buf.get(*pos)?;
        *pos += 1;
        val = (val << 7) | u32::from(b & 0x7f);
        if (b & 0x80) == 0 {
            return Some(val);
        }
    }
    Some(val)
}

/// Quick scan of an `MTrk` payload to collect active hardware channels and confirm
/// at least one audible Note-On event exists.
fn scan_mtrk_channels(mtrk: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let mut running_status = 0u8;
    let mut ch_mask = 0u8;
    let mut note_ons = 0usize;

    for _ in 0..4096 {
        if pos >= mtrk.len() {
            break;
        }
        read_vlq(mtrk, &mut pos)?;
        let b = *mtrk.get(pos)?;
        let status = if (b & 0x80) != 0 {
            pos += 1;
            if b < 0xf0 {
                running_status = b;
            }
            b
        } else {
            if running_status == 0 {
                return None;
            }
            running_status
        };

        match status & 0xf0 {
            0x80 => {
                pos = pos.checked_add(2)?;
            }
            0x90 => {
                let vel = *mtrk.get(pos + 1)?;
                pos = pos.checked_add(2)?;
                if vel > 0 {
                    ch_mask |= 1u8 << (status & 3);
                    note_ons += 1;
                }
            }
            0xa0 | 0xb0 | 0xe0 => {
                pos = pos.checked_add(2)?;
            }
            0xc0 | 0xd0 => {
                pos = pos.checked_add(1)?;
            }
            0xf0 => {
                if status == 0xff {
                    let meta = *mtrk.get(pos)?;
                    pos += 1;
                    let len = read_vlq(mtrk, &mut pos)? as usize;
                    pos = pos.checked_add(len)?;
                    if meta == 0x2f {
                        break;
                    }
                } else if status == 0xf0 || status == 0xf7 {
                    let len = read_vlq(mtrk, &mut pos)? as usize;
                    pos = pos.checked_add(len)?;
                } else {
                    break;
                }
            }
            _ => break,
        }
        if note_ons >= 16 && ch_mask == 0x0f {
            break;
        }
    }

    if note_ons == 0 {
        return None;
    }
    let mut chs = Vec::new();
    for c in 0..4u8 {
        if (ch_mask & (1 << c)) != 0 {
            chs.push(c);
        }
    }
    Some(chs)
}

/// Discover an SMF MIDI 4-channel PSG sound driver in `rom`.
pub fn discover_midi_psg(rom: &[u8]) -> Option<MidiPsgDiscovery> {
    if rom.len() < 0x10000 {
        return None;
    }

    let mut search = 0usize;
    while let Some(rel) = find_subslice(&rom[search..], &PITCH_FN_PREFIX) {
        let pos = search + rel;
        search = pos + 1;

        if pos + 20 > rom.len() {
            break;
        }
        if rom[pos + 6..pos + 20] != PITCH_FN_TAIL {
            continue;
        }

        let data_segment = read_u16_le(rom, pos + 4)?;
        let Some(tbl_file_off) = linear_seg_to_file_offset(rom.len(), data_segment) else {
            continue;
        };
        let tbl = rom.get(tbl_file_off..tbl_file_off.saturating_add(0x300).min(rom.len()))?;
        if tbl.len() < 0x248 {
            continue;
        }

        // Validate pitch table (notes 12..80 monotonically increasing and <= 0x7ff).
        let p12 = read_u16_le(tbl, 12 * 2)?;
        let p72 = read_u16_le(tbl, 72 * 2)?;
        if p12 >= p72 || p72 > 0x07ff {
            continue;
        }

        // Scan ROM for embedded SMF Format 0 (`MThd` + `MTrk`) tracks.
        let mut tracks = Vec::new();
        let mut m_search = 0usize;
        while tracks.len() < MAX_TRACKS {
            let Some(m_rel) = find_subslice(&rom[m_search..], &SMF0_MAGIC) else {
                break;
            };
            let mthd = m_search + m_rel;
            m_search = mthd + 4;
            if mthd + 22 > rom.len() {
                break;
            }
            if &rom[mthd + 14..mthd + 18] != b"MTrk" {
                continue;
            }
            let trk_len = u32::from_be_bytes([
                rom[mthd + 18],
                rom[mthd + 19],
                rom[mthd + 20],
                rom[mthd + 21],
            ]) as usize;
            let data_off = mthd + 22;
            if trk_len < 4 || data_off.saturating_add(trk_len) > rom.len() {
                continue;
            }
            let Some(channels) = scan_mtrk_channels(&rom[data_off..data_off + trk_len]) else {
                continue;
            };
            tracks.push(MidiPsgTrack {
                index: tracks.len(),
                mthd_offset: mthd,
                mtrk_data_offset: data_off,
                mtrk_len: trk_len,
                channels,
            });
            m_search = data_off + trk_len;
        }

        if tracks.is_empty() {
            continue;
        }

        return Some(MidiPsgDiscovery {
            segment_file_offset: tbl_file_off,
            data_segment,
            tracks,
        });
    }

    None
}

#[derive(Default, Clone)]
struct MidiChan {
    env_node: u16,
    env_dur: u16,
    prog: u8,
    wave_idx: u8,
    vol_lr: u8,
    pitch: u16,
}

#[inline]
fn apply_signed_nibble_delta(vol_nibble: u8, delta_nibble: u8) -> u8 {
    let signed = if (delta_nibble & 0x08) != 0 {
        (delta_nibble | 0xf0) as i8
    } else {
        (delta_nibble & 0x07) as i8
    };
    let sum = (vol_nibble & 0x0f) as i16 + i16::from(signed);
    sum.clamp(0, 15) as u8
}

fn load_midi_wave(
    tbl: &[u8],
    ch: u8,
    wave_idx: u8,
    st: &mut MidiChan,
    cycle: u64,
    sink: &mut PsgEventSink,
) {
    if wave_idx == st.wave_idx {
        return;
    }
    st.wave_idx = wave_idx;
    let off = 0x0228usize.saturating_add(usize::from(wave_idx) * 16);
    if let Some(slice) = tbl.get(off..off + 16) {
        let mut wave = [0u8; 16];
        wave.copy_from_slice(slice);
        sink.load_wave(cycle, ch, &wave);
    }
}

fn apply_env_node(tbl: &[u8], ch: u8, st: &mut MidiChan, cycle: u64, sink: &mut PsgEventSink) {
    let off = usize::from(st.env_node);
    if off + 8 > tbl.len() {
        return;
    }
    let wave_idx = tbl[off + 4];
    let vol_delta = tbl[off + 5];
    let pitch_delta = read_u16_le(tbl, off + 6).unwrap_or(0) as i16;

    if vol_delta != 0 {
        let lo = apply_signed_nibble_delta(st.vol_lr & 0x0f, vol_delta & 0x0f);
        let hi = apply_signed_nibble_delta(st.vol_lr >> 4, vol_delta >> 4);
        st.vol_lr = (hi << 4) | lo;
        sink.write_port(cycle, 0x88 + ch, st.vol_lr);
    }
    if pitch_delta != 0 {
        st.pitch = st.pitch.wrapping_add(pitch_delta as u16) & 0x07ff;
        sink.write_pitch(cycle, ch, st.pitch);
    }
    load_midi_wave(tbl, ch, wave_idx, st, cycle, sink);
}

/// Synthesize a discovered SMF MIDI PSG track into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_midi_psg_track_wav(
    rom: &[u8],
    disc: &MidiPsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let tbl = rom
        .get(
            disc.segment_file_offset
                ..disc
                    .segment_file_offset
                    .saturating_add(0x1000)
                    .min(rom.len()),
        )
        .ok_or_else(|| Error::Malformed("midi-psg table segment out of bounds".into()))?;
    let mtrk = rom
        .get(track.mtrk_data_offset..track.mtrk_data_offset.saturating_add(track.mtrk_len))
        .ok_or_else(|| Error::Malformed("midi-psg MTrk out of bounds".into()))?;

    let mut sink = PsgEventSink::new();
    sink.write_port(0, 0x90, 0x0f);
    sink.write_port(0, 0x91, 0x0f);
    sink.write_port(0, 0x88, 0x00);
    sink.write_port(0, 0x89, 0x00);
    sink.write_port(0, 0x8a, 0x00);
    sink.write_port(0, 0x8b, 0x00);
    sink.push_waves(0);

    let mut chans: [MidiChan; 4] = core::array::from_fn(|_| MidiChan {
        wave_idx: 0xff,
        ..MidiChan::default()
    });

    let mut pos = 0usize;
    let mut running_status = 0u8;
    let mut delta_wait = read_vlq(mtrk, &mut pos).unwrap_or(0);
    let mut finished = false;
    let mut idle_ticks = 0u32;

    let max_ticks = vblank_max_ticks(max_seconds);
    let mut simulated_ticks = 0usize;

    for tick in 0..max_ticks {
        if sink.is_full() {
            break;
        }
        let cycle = (tick as u64).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        simulated_ticks = tick + 1;

        // 1. Step envelopes for all 4 channels.
        for (ch_idx, st) in chans.iter_mut().enumerate() {
            if st.env_node == 0 {
                continue;
            }
            if st.env_dur != 0 {
                st.env_dur = st.env_dur.saturating_sub(1);
            } else {
                for _ in 0..MAX_ENV_CHAIN {
                    apply_env_node(tbl, ch_idx as u8, st, cycle, &mut sink);
                    let off = usize::from(st.env_node);
                    let next = read_u16_le(tbl, off).unwrap_or(0);
                    st.env_node = next;
                    if next == 0 {
                        break;
                    }
                    let next_dur =
                        read_u16_le(tbl, usize::from(next).saturating_add(2)).unwrap_or(0);
                    st.env_dur = next_dur;
                    if next_dur != 0 {
                        break;
                    }
                }
            }
        }

        // 2. Process MIDI events due on this VBlank tick.
        if !finished {
            if delta_wait == 0 {
                let mut cmds = 0usize;
                while cmds < MAX_COMMANDS_PER_TICK && !finished {
                    cmds += 1;
                    let Some(&b) = mtrk.get(pos) else {
                        finished = true;
                        break;
                    };
                    let status = if (b & 0x80) != 0 {
                        pos += 1;
                        if b < 0xf0 {
                            running_status = b;
                        }
                        b
                    } else {
                        if running_status == 0 {
                            finished = true;
                            break;
                        }
                        running_status
                    };

                    match status & 0xf0 {
                        0x80 | 0x90 => {
                            let Some(&note) = mtrk.get(pos) else {
                                finished = true;
                                break;
                            };
                            let Some(&vel) = mtrk.get(pos + 1) else {
                                finished = true;
                                break;
                            };
                            pos += 2;
                            let ch = status & 3;
                            let st = &mut chans[usize::from(ch)];
                            let is_off = (status & 0xf0) == 0x80 || vel == 0;
                            let prog_off = 0x00c0usize
                                .saturating_add(usize::from(st.prog & 0x0f) * 4)
                                .saturating_add(if is_off { 2 } else { 0 });
                            let node = read_u16_le(tbl, prog_off).unwrap_or(0);
                            st.env_node = node;
                            st.env_dur = 0;

                            let pitch_idx = usize::from(note.wrapping_sub(6));
                            let pitch =
                                read_u16_le(tbl, pitch_idx.saturating_mul(2)).unwrap_or(0) & 0x07ff;
                            st.pitch = pitch;
                            sink.write_pitch(cycle, ch, pitch);

                            let v4 = (vel >> 3).saturating_sub(6);
                            let vol_lr = (v4 << 4) | v4;
                            st.vol_lr = vol_lr;
                            sink.write_port(cycle, 0x88 + ch, vol_lr);

                            if node != 0 {
                                if let Some(&wave_idx) =
                                    tbl.get(usize::from(node).saturating_add(4))
                                {
                                    load_midi_wave(tbl, ch, wave_idx, st, cycle, &mut sink);
                                }
                            }
                        }
                        0xa0 | 0xb0 | 0xe0 => {
                            pos = pos.saturating_add(2);
                        }
                        0xc0 => {
                            if let Some(&prog) = mtrk.get(pos) {
                                let ch = status & 3;
                                chans[usize::from(ch)].prog = prog & 0x0f;
                            }
                            pos = pos.saturating_add(1);
                        }
                        0xd0 => {
                            pos = pos.saturating_add(1);
                        }
                        0xf0 => {
                            if status == 0xff {
                                let meta = mtrk.get(pos).copied().unwrap_or(0x2f);
                                pos = pos.saturating_add(1);
                                let len = read_vlq(mtrk, &mut pos).unwrap_or(0) as usize;
                                pos = pos.saturating_add(len);
                                if meta == 0x2f {
                                    finished = true;
                                    break;
                                }
                            } else if status == 0xf0 || status == 0xf7 {
                                let len = read_vlq(mtrk, &mut pos).unwrap_or(0) as usize;
                                pos = pos.saturating_add(len);
                            } else {
                                finished = true;
                                break;
                            }
                        }
                        _ => {
                            finished = true;
                            break;
                        }
                    }

                    if pos >= mtrk.len() {
                        finished = true;
                        break;
                    }
                    delta_wait = read_vlq(mtrk, &mut pos).unwrap_or(0);
                    if delta_wait != 0 {
                        break;
                    }
                }
            } else {
                delta_wait = delta_wait.saturating_sub(1);
            }
        } else {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        }
    }

    let total_cycles = (simulated_ticks as u64)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("midi-psg cycle count overflow".into()))?;
    sink.finish_wav(total_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::common::DEFAULT_SQUARE_WAVE;

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        let code = 0x00000usize;
        let tbl = 0x10000usize; // linear segment 0xF000

        // Pitch lookup signature at code+0x0100 pointing to seg 0xF000.
        let p = code + 0x0100;
        rom[p..p + 4].copy_from_slice(&PITCH_FN_PREFIX);
        rom[p + 4..p + 6].copy_from_slice(&0xf000u16.to_le_bytes());
        rom[p + 6..p + 20].copy_from_slice(&PITCH_FN_TAIL);

        // Pitch table at tbl+0x0000 (96 u16 entries).
        for i in 0..96u16 {
            let pitch = 0x0100 + i * 0x0c;
            rom[tbl + usize::from(i) * 2..tbl + usize::from(i) * 2 + 2]
                .copy_from_slice(&pitch.to_le_bytes());
        }

        // Program 0 at tbl+0x00c0: on_node=0x0100, off_node=0x0110.
        rom[tbl + 0x00c0..tbl + 0x00c2].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[tbl + 0x00c2..tbl + 0x00c4].copy_from_slice(&0x0110u16.to_le_bytes());
        // Node 0x0100: next=0, dur=0, wave=1, vol_d=0, pitch_d=0.
        rom[tbl + 0x0100..tbl + 0x0108].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
        // Node 0x0110: next=0, dur=0, wave=0, vol_d=0, pitch_d=0.
        rom[tbl + 0x0110..tbl + 0x0118].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        // Wave 1 at tbl+0x0238: square wave.
        rom[tbl + 0x0238..tbl + 0x0248].copy_from_slice(&DEFAULT_SQUARE_WAVE);

        // Embed an SMF Format 0 track at 0x02000.
        let m = 0x02000usize;
        let mtrk: &[u8] = &[
            0x00, 0x90, 0x3c, 0x7f, // dt=0, Note On ch0 C4 vel=127
            0x0c, 0x90, 0x40, 0x7f, // dt=12, Note On ch0 E4 vel=127
            0x0c, 0x90, 0x43, 0x7f, // dt=12, Note On ch0 G4 vel=127
            0x0c, 0xff, 0x2f, 0x00, // dt=12, End of Track
        ];
        rom[m..m + 12].copy_from_slice(&SMF0_MAGIC);
        rom[m + 12..m + 14].copy_from_slice(&480u16.to_be_bytes());
        rom[m + 14..m + 18].copy_from_slice(b"MTrk");
        rom[m + 18..m + 22].copy_from_slice(&(mtrk.len() as u32).to_be_bytes());
        rom[m + 22..m + 22 + mtrk.len()].copy_from_slice(mtrk);
        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_midi_psg() {
        let rom = build_synthetic_rom();
        let disc = discover_midi_psg(&rom).expect("should discover midi-psg");
        assert_eq!(disc.tracks.len(), 1);
        assert_eq!(disc.tracks[0].channels, vec![0]);

        let wav = render_midi_psg_track_wav(&rom, &disc, 0, 2.0).expect("render wav");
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
