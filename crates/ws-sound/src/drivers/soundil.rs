//! SoundIL (`FRMD` / `FRSI`) PSG sound driver discovery and bounded preview synthesis.
//!
//! Architecture:
//! - Self-describing `FRSI` instrument bank containing 16-byte 4-bit waveforms,
//!   attack/release volume envelopes, pitch LFOs, channel-4 noise drum patches,
//!   and 3-byte instrument presets.
//! - Self-describing `FRMD` 4-channel music chunks with per-track hardware
//!   channel assignment (`0..=3`) and BPM tempo (`div_reload = 1875 / bpm`
//!   driven by a 750 Hz HBlank timer, i.e. 16 scanlines per base tick).
//! - Pure 4-channel WonderSwan PSG + channel-4 LFSR noise (no Sound DMA).

use crate::hardware::OUTPUT_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack, MAX_RENDER_SECONDS, PREVIEW_MAX_EVENTS};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};

/// HBlank base timer period in CPU cycles (16 scanlines * 256 cycles = 4096 cycles, 750 Hz).
const CYCLES_PER_BASE_TICK: u64 = 16 * 256;
/// Tempo numerator (`1875 / bpm` base ticks per sequencer tick).
const TEMPO_NUMERATOR: u32 = 1875;
/// Maximum non-blocking commands executed per channel per sequencer tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Maximum loop stack depth per channel.
const MAX_LOOP_STACK: usize = 8;
/// Silence tail in sequencer ticks appended after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 16;

/// Default 16-byte 4-bit waveform loaded into all four channels on driver reset.
const DEFAULT_WAVE: [u8; 16] = [
    0xa8, 0xdc, 0xee, 0xef, 0xde, 0xbc, 0x9a, 0x89, 0x67, 0x56, 0x34, 0x12, 0x01, 0x11, 0x32, 0x75,
];

/// 86-entry 11-bit WonderSwan period table covering note indices `0x1F..=0x74`.
const PITCH_TABLE: [u16; 86] = [
    0x004d, 0x00bb, 0x0124, 0x0186, 0x01e3, 0x023b, 0x028e, 0x02dc, 0x0326, 0x036c, 0x03ae, 0x03ec,
    0x0426, 0x045e, 0x0492, 0x04c3, 0x04f2, 0x051e, 0x0547, 0x056e, 0x0593, 0x05b6, 0x05d7, 0x05f6,
    0x0613, 0x062f, 0x0649, 0x0662, 0x0679, 0x068f, 0x06a3, 0x06b7, 0x06ca, 0x06db, 0x06eb, 0x06fb,
    0x070a, 0x0717, 0x0724, 0x0731, 0x073c, 0x0747, 0x0752, 0x075c, 0x0765, 0x076d, 0x0776, 0x077d,
    0x0785, 0x078c, 0x0792, 0x0798, 0x079e, 0x07a4, 0x07a9, 0x07ae, 0x07b2, 0x07b7, 0x07bb, 0x07bf,
    0x07c2, 0x07c6, 0x07c9, 0x07cc, 0x07cf, 0x07d2, 0x07d4, 0x07d7, 0x07d9, 0x07db, 0x07dd, 0x07df,
    0x07e1, 0x07e3, 0x07e5, 0x07e6, 0x07e8, 0x07e9, 0x07ea, 0x07eb, 0x07ed, 0x07ee, 0x07ef, 0x07f0,
    0x07f1, 0x07f1,
];

/// One discovered `FRMD` song chunk in a ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundIlTrack {
    pub offset: usize,
    pub len: usize,
    pub bpm: u16,
    pub hw_channels: [u8; 4],
    pub channel_offsets: [u16; 4],
}

/// Complete discovery result for a SoundIL (`FRMD` / `FRSI`) ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundIlDiscovery {
    pub frsi_offset: usize,
    pub frsi_len: usize,
    pub tracks: Vec<SoundIlTrack>,
}

impl SoundIlDiscovery {
    /// Convert discovered `FRMD` chunks into shared `DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.tracks
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let mut channels: Vec<u8> = t
                    .channel_offsets
                    .iter()
                    .enumerate()
                    .filter(|(_, &off)| off != 0)
                    .map(|(i, _)| t.hw_channels[i])
                    .collect();
                channels.sort_unstable();
                channels.dedup();
                let track_count = channels.len().max(1) as u16;
                DiscoveredTrack {
                    index: idx,
                    name: format!("BGM {:02}", idx + 1),
                    offset: t.offset,
                    first_track: idx as u16,
                    track_count,
                    channels,
                    estimated_seconds: 30.0,
                    kind: "bgm".to_owned(),
                }
            })
            .collect()
    }
}

fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

/// Validate an `FRSI` instrument bank header at `off` and return its byte length.
fn validate_frsi(rom: &[u8], off: usize) -> Option<usize> {
    if rom.get(off..off.checked_add(4)?)? != b"FRSI" {
        return None;
    }
    let paras = usize::from(read_u16_le(rom, off + 4)?);
    let len = paras.checked_mul(16)?;
    if len < 0x20 || off.checked_add(len)? > rom.len() {
        return None;
    }
    let bank = &rom[off..off + len];
    let wave_off = usize::from(read_u16_le(bank, 0x08)?);
    let wave_cnt = usize::from(read_u16_le(bank, 0x0a)?);
    let env_off = usize::from(read_u16_le(bank, 0x0c)?);
    let env_cnt = usize::from(read_u16_le(bank, 0x0e)?);
    let lfo_off = usize::from(read_u16_le(bank, 0x10)?);
    let lfo_cnt = usize::from(read_u16_le(bank, 0x12)?);
    let drum_off = usize::from(read_u16_le(bank, 0x14)?);
    let drum_cnt = usize::from(read_u16_le(bank, 0x16)?);
    let preset_off = usize::from(read_u16_le(bank, 0x18)?);
    let preset_cnt = usize::from(read_u16_le(bank, 0x1a)?);

    if wave_cnt == 0 || wave_cnt > 256 || wave_off.checked_add(wave_cnt * 16)? > len {
        return None;
    }
    if env_cnt > 256 || env_off.checked_add(env_cnt * 4)? > len {
        return None;
    }
    if lfo_cnt > 256 || lfo_off.checked_add(lfo_cnt * 2)? > len {
        return None;
    }
    if drum_cnt > 64 || drum_off.checked_add(drum_cnt * 2)? > len {
        return None;
    }
    if preset_cnt > 256 || preset_off.checked_add(preset_cnt * 4)? > len {
        return None;
    }
    Some(len)
}

/// Validate an `FRMD` song chunk at `off`.
fn validate_frmd(rom: &[u8], off: usize) -> Option<SoundIlTrack> {
    if rom.get(off..off.checked_add(4)?)? != b"FRMD" {
        return None;
    }
    let paras = usize::from(read_u16_le(rom, off + 4)?);
    let len = paras.checked_mul(16)?;
    if !(0x18..=0x10000).contains(&len) || off.checked_add(len)? > rom.len() {
        return None;
    }
    let bpm = read_u16_le(rom, off + 8)?;
    if bpm == 0 || bpm > 1000 {
        return None;
    }
    let hw_channels = [rom[off + 12], rom[off + 13], rom[off + 14], rom[off + 15]];
    if hw_channels.iter().any(|&c| c >= 4) {
        return None;
    }
    let mut channel_offsets = [0u16; 4];
    let mut active = 0usize;
    for (i, slot) in channel_offsets.iter_mut().enumerate() {
        let co = read_u16_le(rom, off + 16 + i * 2)?;
        if co != 0 {
            if usize::from(co) < 0x18 || usize::from(co) >= len {
                return None;
            }
            active += 1;
        }
        *slot = co;
    }
    if active == 0 {
        return None;
    }
    Some(SoundIlTrack {
        offset: off,
        len,
        bpm,
        hw_channels,
        channel_offsets,
    })
}

/// Auto-detect a SoundIL (`FRSI` + `FRMD`) sound driver and its tracks in `rom`.
pub fn discover_soundil(rom: &[u8]) -> Result<SoundIlDiscovery> {
    if rom.len() < 0x40 {
        return Err(Error::Malformed("ROM too small for SoundIL driver".into()));
    }

    let mut frsi: Option<(usize, usize)> = None;
    let mut pos = 0usize;
    while pos + 4 <= rom.len() {
        if let Some(rel) = rom[pos..].windows(4).position(|w| w == b"FRSI") {
            let at = pos + rel;
            if let Some(len) = validate_frsi(rom, at) {
                frsi = Some((at, len));
                break;
            }
            pos = at + 4;
        } else {
            break;
        }
    }
    let (frsi_offset, frsi_len) =
        frsi.ok_or_else(|| Error::Malformed("no valid FRSI instrument bank found".into()))?;

    let mut tracks = Vec::new();
    pos = 0;
    while pos + 4 <= rom.len() {
        if let Some(rel) = rom[pos..].windows(4).position(|w| w == b"FRMD") {
            let at = pos + rel;
            if let Some(track) = validate_frmd(rom, at) {
                pos = at + track.len;
                tracks.push(track);
                if tracks.len() >= 128 {
                    break;
                }
                continue;
            }
            pos = at + 4;
        } else {
            break;
        }
    }
    if tracks.is_empty() {
        return Err(Error::Malformed("no valid FRMD music chunks found".into()));
    }

    Ok(SoundIlDiscovery {
        frsi_offset,
        frsi_len,
        tracks,
    })
}

/// Exact SoundIL nibble volume mixing table (`0x44a` in SoundIL 0.9).
fn mix_nibble(vol: u8, env: u8) -> u8 {
    let v = vol & 0x0f;
    let e = env & 0x0f;
    if v == 0 || e == 0 || v + e <= 14 {
        0
    } else if v + e == 15 {
        1
    } else {
        v + e - 15
    }
}

struct FrsiBank<'a> {
    data: &'a [u8],
    wave_off: usize,
    wave_cnt: usize,
    env_off: usize,
    env_cnt: usize,
    lfo_off: usize,
    lfo_cnt: usize,
    drum_off: usize,
    drum_cnt: usize,
    preset_off: usize,
    preset_cnt: usize,
}

impl<'a> FrsiBank<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        Some(Self {
            data,
            wave_off: usize::from(read_u16_le(data, 0x08)?),
            wave_cnt: usize::from(read_u16_le(data, 0x0a)?),
            env_off: usize::from(read_u16_le(data, 0x0c)?),
            env_cnt: usize::from(read_u16_le(data, 0x0e)?),
            lfo_off: usize::from(read_u16_le(data, 0x10)?),
            lfo_cnt: usize::from(read_u16_le(data, 0x12)?),
            drum_off: usize::from(read_u16_le(data, 0x14)?),
            drum_cnt: usize::from(read_u16_le(data, 0x16)?),
            preset_off: usize::from(read_u16_le(data, 0x18)?),
            preset_cnt: usize::from(read_u16_le(data, 0x1a)?),
        })
    }

    fn waveform(&self, id: u8) -> Option<&'a [u8]> {
        let idx = usize::from(id);
        if idx >= self.wave_cnt {
            return None;
        }
        let off = self.wave_off + idx * 16;
        self.data.get(off..off + 16)
    }

    fn env_attack_off(&self, id_1based: u8) -> u16 {
        if id_1based == 0 {
            return 0;
        }
        let idx = usize::from(id_1based - 1);
        if idx >= self.env_cnt {
            return 0;
        }
        read_u16_le(self.data, self.env_off + idx * 4).unwrap_or(0)
    }

    fn env_release_off(&self, id_1based: u8) -> u16 {
        if id_1based == 0 {
            return 0;
        }
        let idx = usize::from(id_1based - 1);
        if idx >= self.env_cnt {
            return 0;
        }
        read_u16_le(self.data, self.env_off + idx * 4 + 2).unwrap_or(0)
    }

    fn lfo_off(&self, id_1based: u8) -> u16 {
        if id_1based == 0 {
            return 0;
        }
        let idx = usize::from(id_1based - 1);
        if idx >= self.lfo_cnt {
            return 0;
        }
        read_u16_le(self.data, self.lfo_off + idx * 2).unwrap_or(0)
    }

    fn drum_entry(&self, idx: u8) -> Option<(u16, i8, u8)> {
        let i = usize::from(idx);
        if i >= self.drum_cnt {
            return None;
        }
        let off = usize::from(read_u16_le(self.data, self.drum_off + i * 2)?);
        if off == 0 || off + 4 > self.data.len() {
            return None;
        }
        let word = read_u16_le(self.data, off)?;
        let detune = self.data[off + 2] as i8;
        let env_id = self.data[off + 3];
        Some((word, detune, env_id))
    }

    fn preset(&self, id: u8) -> Option<(u8, u8, u8)> {
        let i = usize::from(id);
        if i >= self.preset_cnt {
            return None;
        }
        let off = self.preset_off + i * 4;
        let b = self.data.get(off..off + 3)?;
        Some((b[0], b[1], b[2]))
    }
}

#[derive(Clone)]
struct ChannelState {
    hw_ch: u8,
    start_off: u16,
    pc: u16,
    wave_id: Option<u8>,
    wave_dirty: bool,
    pitch: u16,
    dur: u8,
    gate: u8,
    last_note: u8,
    volume: u8,
    transpose: i8,
    detune_base: i8,
    detune_cur: i8,
    noise_mode: u8,
    /// Flags matching SoundIL `[bx+0xe]`:
    /// bit 2 (`0x04`): release envelope active
    /// bit 3 (`0x08`): portamento active
    /// bit 4 (`0x10`): tie/slur active
    /// bit 7 (`0x80`): muted
    flags: u8,
    env_id: u8,
    env_ptr: u16,
    env_timer: u8,
    env_vol: u8,
    lfo_id: u8,
    lfo_ptr: u16,
    lfo_timer: u8,
    lfo_delta: i8,
    porta_step: i8,
    porta_rem: u8,
    loop_stack: [u8; MAX_LOOP_STACK],
    loop_depth: usize,
}

impl ChannelState {
    fn new(hw_ch: u8, start_off: u16) -> Self {
        Self {
            hw_ch,
            start_off,
            pc: start_off,
            wave_id: None,
            wave_dirty: false,
            pitch: 0,
            dur: 0,
            gate: 0,
            last_note: 0,
            volume: 0xff,
            transpose: 0,
            detune_base: 0,
            detune_cur: 0,
            noise_mode: 0xff,
            flags: 0,
            env_id: 0,
            env_ptr: 0,
            env_timer: 0,
            env_vol: 0xff,
            lfo_id: 0,
            lfo_ptr: 0,
            lfo_timer: 0,
            lfo_delta: 0,
            porta_step: 0,
            porta_rem: 0,
            loop_stack: [0; MAX_LOOP_STACK],
            loop_depth: 0,
        }
    }

    fn apply_preset(&mut self, bank: &FrsiBank<'_>, preset_id: u8) {
        if let Some((w, e, l)) = bank.preset(preset_id) {
            self.wave_id = Some(w);
            self.wave_dirty = true;
            self.env_id = e;
            self.env_ptr = bank.env_attack_off(e);
            self.lfo_id = l;
            self.lfo_ptr = bank.lfo_off(l);
        }
    }
}

struct SynthState {
    wave_ram: [u8; 64],
    snd_ctrl: u8,
    events: Vec<CycleEvent>,
}

impl SynthState {
    fn new() -> Result<Self> {
        let mut wave_ram = [0u8; 64];
        for ch in 0..4 {
            wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_WAVE);
        }
        let mut events = Vec::with_capacity(4096);
        events.push(CycleEvent {
            cycle: 0,
            action: Action::Waves(WaveBank::decode(&wave_ram)?),
        });
        for &(port, value) in &[
            (0x90, 0x00),
            (0x88, 0x00),
            (0x89, 0x00),
            (0x8a, 0x00),
            (0x8b, 0x00),
            (0x8e, 0x00),
            (0x91, 0x0f),
            (0x94, 0x0f),
        ] {
            events.push(CycleEvent {
                cycle: 0,
                action: Action::Write { port, value },
            });
        }
        Ok(Self {
            wave_ram,
            snd_ctrl: 0,
            events,
        })
    }

    fn write_port(&mut self, cycle: u64, port: u8, value: u8) {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Write { port, value },
            });
        }
    }

    fn write_pitch(&mut self, cycle: u64, hw_ch: u8, pitch: u16) {
        let p = pitch.min(0x07ff);
        let base = 0x80 + hw_ch * 2;
        self.write_port(cycle, base, p as u8);
        self.write_port(cycle, base + 1, (p >> 8) as u8);
    }

    fn write_ctrl(&mut self, cycle: u64, value: u8) {
        if value != self.snd_ctrl {
            self.snd_ctrl = value;
            self.write_port(cycle, 0x90, value);
        }
    }

    fn silence_ch(&mut self, cycle: u64, hw_ch: u8) {
        self.write_port(cycle, 0x88 + hw_ch, 0);
        let next = self.snd_ctrl & !(1u8 << hw_ch);
        self.write_ctrl(cycle, next);
    }

    fn load_wave(&mut self, cycle: u64, hw_ch: u8, wave: &[u8]) {
        if wave.len() < 16 || self.events.len() >= PREVIEW_MAX_EVENTS {
            return;
        }
        let base = usize::from(hw_ch) * 16;
        if self.wave_ram[base..base + 16] != wave[..16] {
            self.wave_ram[base..base + 16].copy_from_slice(&wave[..16]);
            if let Ok(wb) = WaveBank::decode(&self.wave_ram) {
                self.events.push(CycleEvent {
                    cycle,
                    action: Action::Waves(wb),
                });
            }
        }
    }
}

/// Synthesize one discovered SoundIL `FRMD` track into a 16-bit stereo 24 kHz PCM WAV buffer.
pub fn render_soundil_track_wav(
    rom: &[u8],
    disc: &SoundIlDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "soundil track index",
        value: track_index as u64,
    })?;
    let frsi_bytes = rom
        .get(disc.frsi_offset..disc.frsi_offset.saturating_add(disc.frsi_len))
        .ok_or_else(|| Error::Malformed("FRSI bank exceeds ROM bounds".into()))?;
    let bank = FrsiBank::parse(frsi_bytes)
        .ok_or_else(|| Error::Malformed("invalid FRSI instrument bank".into()))?;
    let song = rom
        .get(track.offset..track.offset.saturating_add(track.len))
        .ok_or_else(|| Error::Malformed("FRMD chunk exceeds ROM bounds".into()))?;

    let seconds = clamp_render_seconds(max_seconds);
    let max_cycles = (f64::from(seconds) * f64::from(crate::hardware::CPU_HZ)).round() as u64;

    let mut synth = SynthState::new()?;
    let mut div_reload = (TEMPO_NUMERATOR / u32::from(track.bpm.max(1))).max(1);
    let mut channels: [ChannelState; 4] = core::array::from_fn(|i| {
        let mut ch = ChannelState::new(track.hw_channels[i], track.channel_offsets[i]);
        ch.apply_preset(&bank, 0);
        ch
    });

    let mut cycle = 0u64;
    let mut idle_ticks = 0u32;

    while cycle < max_cycles && synth.events.len() < PREVIEW_MAX_EVENTS {
        for ch_idx in 0..4 {
            if channels[ch_idx].pc == 0 {
                continue;
            }
            tick_channel(
                &mut channels,
                ch_idx,
                song,
                &bank,
                &mut div_reload,
                cycle,
                &mut synth,
            );
        }

        let any_active = channels.iter().any(|c| c.pc != 0);
        if !any_active {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        } else {
            idle_ticks = 0;
        }

        cycle = cycle.saturating_add(u64::from(div_reload) * CYCLES_PER_BASE_TICK);
    }

    let total_cycles = cycle.max(CYCLES_PER_BASE_TICK);
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let frames = usize::try_from(total_cycles / 128)
        .map_err(|_| Error::Malformed("WAV frame count overflow".into()))?
        .clamp(1, max_allowed_frames);

    let pcm = render_cycles(&synth.events, frames, CounterReload::NextPeriod)?;
    pcm.to_wav_bytes()
}

fn note_pitch(note: u8, transpose: i8) -> Option<u16> {
    let n = note.wrapping_add(transpose as u8);
    if !(0x1f..=0x74).contains(&n) {
        None
    } else {
        Some(PITCH_TABLE[usize::from(n - 0x1f)])
    }
}

fn tick_channel(
    channels: &mut [ChannelState; 4],
    ch_idx: usize,
    song: &[u8],
    bank: &FrsiBank<'_>,
    div_reload: &mut u32,
    cycle: u64,
    synth: &mut SynthState,
) {
    // 1. Gate-off check (dur != 0 && gate == 0)
    if channels[ch_idx].dur != 0 && channels[ch_idx].gate == 0 {
        let env_id = channels[ch_idx].env_id;
        let hw = channels[ch_idx].hw_ch;
        if env_id != 0 {
            channels[ch_idx].env_ptr = bank.env_release_off(env_id);
            channels[ch_idx].flags |= 0x04;
            channels[ch_idx].env_timer = 0;
        } else {
            synth.silence_ch(cycle, hw);
        }
        channels[ch_idx].flags &= !0x10;
    }

    // 2. Fetch commands when dur == 0
    if channels[ch_idx].dur == 0 {
        channels[ch_idx].flags &= !0x08;
        let mut cmds = 0usize;
        while cmds < MAX_COMMANDS_PER_TICK && channels[ch_idx].pc != 0 {
            cmds += 1;
            let pc = usize::from(channels[ch_idx].pc);
            let Some(&op) = song.get(pc) else {
                channels[ch_idx].pc = 0;
                synth.silence_ch(cycle, channels[ch_idx].hw_ch);
                break;
            };

            match op {
                0xfa => {
                    synth.silence_ch(cycle, channels[ch_idx].hw_ch);
                    channels[ch_idx].dur = 0;
                    channels[ch_idx].gate = 0;
                    channels[ch_idx].flags &= !0x10;
                    channels[ch_idx].pc = 0;
                    break;
                }
                0xff => {
                    // Loop back to start of channel stream for BGM.
                    let start = channels[ch_idx].start_off;
                    if start == 0 || usize::from(start) >= song.len() {
                        channels[ch_idx].pc = 0;
                        break;
                    }
                    channels[ch_idx].pc = start;
                }
                0xfe => {
                    if let Some(target) = read_u16_le(song, pc + 1) {
                        if usize::from(target) < song.len() {
                            channels[ch_idx].pc = target;
                            continue;
                        }
                    }
                    channels[ch_idx].pc = 0;
                    break;
                }
                0x80 => {
                    let dur = song.get(pc + 1).copied().unwrap_or(1);
                    channels[ch_idx].dur = dur;
                    channels[ch_idx].gate = dur;
                    channels[ch_idx].flags &= !0x10;
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                    break;
                }
                0x81 => {
                    if let Some(&wid) = song.get(pc + 1) {
                        channels[ch_idx].wave_id = Some(wid);
                        channels[ch_idx].wave_dirty = true;
                    }
                    channels[ch_idx].flags &= !0x10;
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x82 => {
                    if let Some(&vol) = song.get(pc + 1) {
                        channels[ch_idx].volume = vol;
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x83 => {
                    if let Some(&eid) = song.get(pc + 1) {
                        channels[ch_idx].env_id = eid;
                        channels[ch_idx].env_ptr = bank.env_attack_off(eid);
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x84 => {
                    if let Some(&d) = song.get(pc + 1) {
                        channels[ch_idx].detune_base = d as i8;
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x85 => {
                    if let Some(&t) = song.get(pc + 1) {
                        channels[ch_idx].transpose = t as i8;
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x86 => {
                    if let Some(&lid) = song.get(pc + 1) {
                        channels[ch_idx].lfo_id = lid;
                        channels[ch_idx].lfo_ptr = bank.lfo_off(lid);
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x87 => {
                    if let Some(&n) = song.get(pc + 1) {
                        channels[ch_idx].noise_mode = n;
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x88 => {
                    if let Some(bpm) = read_u16_le(song, pc + 1) {
                        if bpm > 0 {
                            *div_reload = (TEMPO_NUMERATOR / u32::from(bpm)).max(1);
                        }
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(3);
                }
                0x89 => {
                    if let Some(&pid) = song.get(pc + 1) {
                        channels[ch_idx].apply_preset(bank, pid);
                    }
                    channels[ch_idx].flags &= !0x10;
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0x8a => {
                    // Portamento: 0x8a <target_note> <start_note> <dur> <gate>
                    let Some(&target_note) = song.get(pc + 1) else {
                        channels[ch_idx].pc = 0;
                        break;
                    };
                    let Some(&start_note) = song.get(pc + 2) else {
                        channels[ch_idx].pc = 0;
                        break;
                    };
                    let Some(&dur) = song.get(pc + 3) else {
                        channels[ch_idx].pc = 0;
                        break;
                    };
                    if dur == 0 {
                        channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(5);
                        continue;
                    }
                    let tr = channels[ch_idx].transpose;
                    let p_start = note_pitch(start_note, tr).unwrap_or(0);
                    let p_target = note_pitch(target_note, tr).unwrap_or(p_start);
                    let diff = i32::from(p_target) - i32::from(p_start);
                    let step = (diff / i32::from(dur)).clamp(-128, 127) as i8;
                    let rem = (diff % i32::from(dur)).unsigned_abs().min(255) as u8;
                    channels[ch_idx].porta_step = step;
                    channels[ch_idx].porta_rem = rem;
                    channels[ch_idx].flags |= 0x08;
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                    // Fall through to trigger `start_note` at the updated pc.
                    trigger_note(&mut channels[ch_idx], start_note, song, bank, cycle, synth);
                    break;
                }
                0x8b => {
                    channels[ch_idx].flags ^= 0x80;
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(1);
                }
                0x8c => {
                    for (i, c) in channels.iter_mut().enumerate() {
                        if i == ch_idx {
                            c.flags &= !0x80;
                        } else {
                            c.flags |= 0x80;
                        }
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(1);
                }
                0x8d => {
                    for c in channels.iter_mut() {
                        c.flags &= !0x80;
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(1);
                }
                0xfc => {
                    if let Some(&cnt) = song.get(pc + 1) {
                        if channels[ch_idx].loop_depth < MAX_LOOP_STACK {
                            let d = channels[ch_idx].loop_depth;
                            channels[ch_idx].loop_stack[d] = cnt;
                            channels[ch_idx].loop_depth += 1;
                        }
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(2);
                }
                0xfd => {
                    if channels[ch_idx].loop_depth > 0 {
                        let d = channels[ch_idx].loop_depth - 1;
                        let rem = channels[ch_idx].loop_stack[d].wrapping_sub(1);
                        channels[ch_idx].loop_stack[d] = rem;
                        if rem != 0 {
                            if let Some(target) = read_u16_le(song, pc + 1) {
                                if usize::from(target) < song.len() {
                                    channels[ch_idx].pc = target;
                                    continue;
                                }
                            }
                        } else {
                            channels[ch_idx].loop_depth -= 1;
                        }
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(3);
                }
                0xfb => {
                    let exit = channels[ch_idx].loop_depth > 0
                        && channels[ch_idx].loop_stack[channels[ch_idx].loop_depth - 1] == 1;
                    if exit {
                        if let Some(target) = read_u16_le(song, pc + 1) {
                            if usize::from(target) < song.len() {
                                channels[ch_idx].pc = target;
                                continue;
                            }
                        }
                    }
                    channels[ch_idx].pc = channels[ch_idx].pc.wrapping_add(3);
                }
                0x00..=0x7f => {
                    channels[ch_idx].flags &= !0x08;
                    trigger_note(&mut channels[ch_idx], op, song, bank, cycle, synth);
                    break;
                }
                0xc0..=0xcf => {
                    trigger_drum(&mut channels[ch_idx], op - 0xc0, song, bank, cycle, synth);
                    break;
                }
                _ => {
                    // Unknown byte: stop channel safely.
                    channels[ch_idx].pc = 0;
                    break;
                }
            }
        }
    }

    // 3. Per-tick envelope, volume, LFO, portamento, and pitch update
    let ch = &mut channels[ch_idx];
    if ch.env_ptr != 0 {
        if ch.flags & 0x04 != 0 {
            // Release envelope
            if ch.env_timer == 0 {
                let ptr = usize::from(ch.env_ptr);
                let word = read_u16_le(bank.data, ptr).unwrap_or(0);
                if word == 0 {
                    ch.env_ptr = 0;
                    ch.flags &= !0x04;
                    synth.silence_ch(cycle, ch.hw_ch);
                } else {
                    ch.env_timer = word as u8;
                    let dec_r = ((word >> 8) & 0x0f) as u8;
                    let dec_l = ((word >> 12) & 0x0f) as u8;
                    let cur_r = (ch.env_vol & 0x0f).saturating_sub(dec_r);
                    let cur_l = ((ch.env_vol >> 4) & 0x0f).saturating_sub(dec_l);
                    ch.env_vol = (cur_l << 4) | cur_r;
                }
            }
            if ch.env_vol == 0 {
                ch.env_ptr = 0;
                ch.flags &= !0x04;
                synth.silence_ch(cycle, ch.hw_ch);
            }
        } else if ch.env_timer == 0 {
            // Attack / sustain envelope
            for _ in 0..8 {
                let ptr = usize::from(ch.env_ptr);
                let word = read_u16_le(bank.data, ptr).unwrap_or(0);
                if word == 0 {
                    let loop_off = read_u16_le(bank.data, ptr + 2).unwrap_or(0);
                    if loop_off == 0 || usize::from(loop_off) >= bank.data.len() {
                        ch.env_ptr = 0;
                        break;
                    }
                    ch.env_ptr = loop_off;
                } else {
                    ch.env_timer = word as u8;
                    ch.env_vol = (word >> 8) as u8;
                    ch.env_ptr = ch.env_ptr.wrapping_add(2);
                    break;
                }
            }
        }
    } else {
        ch.env_vol = 0xff;
    }

    // Write mixed channel volume
    if ch.flags & 0x80 != 0 {
        synth.write_port(cycle, 0x88 + ch.hw_ch, 0);
    } else {
        let out_l = mix_nibble(ch.volume >> 4, ch.env_vol >> 4);
        let out_r = mix_nibble(ch.volume & 0x0f, ch.env_vol & 0x0f);
        synth.write_port(cycle, 0x88 + ch.hw_ch, (out_l << 4) | out_r);
    }

    // Pitch LFO
    if ch.lfo_ptr != 0 {
        if ch.lfo_timer == 0 {
            for _ in 0..8 {
                let ptr = usize::from(ch.lfo_ptr);
                let word = read_u16_le(bank.data, ptr).unwrap_or(0);
                if word == 0 {
                    let loop_off = read_u16_le(bank.data, ptr + 2).unwrap_or(0);
                    if loop_off == 0 || usize::from(loop_off) >= bank.data.len() {
                        ch.lfo_ptr = 0;
                        break;
                    }
                    ch.lfo_ptr = loop_off;
                } else {
                    ch.lfo_timer = word as u8;
                    ch.lfo_delta = (word >> 8) as i8;
                    ch.lfo_ptr = ch.lfo_ptr.wrapping_add(2);
                    break;
                }
            }
        }
    } else {
        ch.lfo_delta = 0;
    }

    // Portamento + detune + LFO
    if ch.flags & 0x08 != 0 {
        ch.pitch = ch.pitch.wrapping_add(ch.porta_step as i16 as u16);
        if ch.porta_rem != 0 {
            ch.porta_rem -= 1;
            if ch.porta_step < 0 {
                ch.pitch = ch.pitch.wrapping_sub(1);
            } else {
                ch.pitch = ch.pitch.wrapping_add(1);
            }
        }
    }
    ch.pitch = ch.pitch.wrapping_add(ch.detune_cur as i16 as u16);
    let out_pitch = ch.pitch.wrapping_add(ch.lfo_delta as i16 as u16).min(0x07ff);
    synth.write_pitch(cycle, ch.hw_ch, out_pitch);

    // Decrement timers
    ch.env_timer = ch.env_timer.saturating_sub(1);
    ch.lfo_timer = ch.lfo_timer.saturating_sub(1);
    ch.dur = ch.dur.saturating_sub(1);
    ch.gate = ch.gate.saturating_sub(1);
}

fn trigger_note(
    ch: &mut ChannelState,
    note: u8,
    song: &[u8],
    bank: &FrsiBank<'_>,
    cycle: u64,
    synth: &mut SynthState,
) {
    let pc = usize::from(ch.pc);
    ch.flags &= !0x04;
    let Some(pitch) = note_pitch(note, ch.transpose) else {
        let dur = song.get(pc + 1).copied().unwrap_or(1);
        ch.dur = dur;
        ch.gate = dur;
        ch.flags &= !0x10;
        ch.pc = ch.pc.wrapping_add(3);
        return;
    };

    ch.pitch = pitch;
    if ch.wave_dirty {
        ch.wave_dirty = false;
        if let Some(wid) = ch.wave_id {
            if let Some(wave) = bank.waveform(wid) {
                synth.load_wave(cycle, ch.hw_ch, wave);
            }
        }
        ch.flags &= !0x10;
    }
    synth.write_pitch(cycle, ch.hw_ch, pitch);

    let mut ctrl = synth.snd_ctrl;
    if ch.hw_ch == 3 {
        if ch.noise_mode != 0xff {
            ctrl |= 0x80;
            synth.write_port(cycle, 0x8e, (ch.noise_mode & 7) | 0x18);
        } else {
            ctrl &= !0x80;
        }
    }
    ctrl |= 1u8 << ch.hw_ch;
    synth.write_ctrl(cycle, ctrl);

    ch.detune_cur = ch.detune_base;
    let tied_same = (ch.flags & 0x10 != 0) && ch.last_note == note;
    if ch.env_id != 0 {
        if !tied_same {
            ch.env_ptr = bank.env_attack_off(ch.env_id);
            ch.env_timer = 0;
        }
    } else {
        ch.env_ptr = 0;
        ch.env_timer = 0;
    }
    if ch.lfo_id != 0 {
        if !tied_same {
            ch.lfo_ptr = bank.lfo_off(ch.lfo_id);
            ch.lfo_timer = 0;
        }
    } else {
        ch.lfo_ptr = 0;
        ch.lfo_timer = 0;
    }

    let dur = song.get(pc + 1).copied().unwrap_or(1);
    let gate = song.get(pc + 2).copied().unwrap_or(dur).min(dur);
    ch.dur = dur;
    ch.gate = gate;
    if dur == gate {
        ch.flags |= 0x10;
    } else {
        ch.flags &= !0x10;
    }
    ch.last_note = note;
    ch.pc = ch.pc.wrapping_add(3);
}

fn trigger_drum(
    ch: &mut ChannelState,
    drum_idx: u8,
    song: &[u8],
    bank: &FrsiBank<'_>,
    cycle: u64,
    synth: &mut SynthState,
) {
    let pc = usize::from(ch.pc);
    if ch.hw_ch == 3 {
        if let Some((word, detune, env_id)) = bank.drum_entry(drum_idx) {
            ch.detune_cur = detune;
            if env_id != 0 {
                ch.env_ptr = bank.env_attack_off(env_id);
                ch.env_timer = 0;
            } else {
                ch.env_ptr = 0;
            }
            ch.pitch = word & 0x07ff;
            let tap = ((word >> 13) & 7) as u8;
            let mut ctrl = synth.snd_ctrl | 0x80;
            synth.write_ctrl(cycle, ctrl);
            synth.write_pitch(cycle, 3, ch.pitch);
            synth.write_port(cycle, 0x8e, tap | 0x18);
            ctrl |= 1u8 << 3;
            synth.write_ctrl(cycle, ctrl);
        }
        let dur = song.get(pc + 1).copied().unwrap_or(1);
        let gate = song.get(pc + 2).copied().unwrap_or(dur);
        ch.dur = dur;
        ch.gate = gate;
        ch.wave_dirty = true;
        ch.flags &= !0x10;
        ch.last_note = 0xc0 + drum_idx;
    }
    ch.pc = ch.pc.wrapping_add(3);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_soundil_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x400];
        // Minimal FRSI bank at 0x40 (len = 0x60 = 6 paragraphs)
        let f = 0x40;
        rom[f..f + 4].copy_from_slice(b"FRSI");
        rom[f + 4..f + 6].copy_from_slice(&6u16.to_le_bytes());
        rom[f + 8..f + 10].copy_from_slice(&0x20u16.to_le_bytes()); // wave_off
        rom[f + 10..f + 12].copy_from_slice(&1u16.to_le_bytes()); // wave_cnt
        rom[f + 12..f + 14].copy_from_slice(&0x30u16.to_le_bytes()); // env_off
        rom[f + 14..f + 16].copy_from_slice(&1u16.to_le_bytes()); // env_cnt
        rom[f + 16..f + 18].copy_from_slice(&0x34u16.to_le_bytes()); // lfo_off
        rom[f + 18..f + 20].copy_from_slice(&0u16.to_le_bytes()); // lfo_cnt
        rom[f + 20..f + 22].copy_from_slice(&0x34u16.to_le_bytes()); // drum_off
        rom[f + 22..f + 24].copy_from_slice(&0u16.to_le_bytes()); // drum_cnt
        rom[f + 24..f + 26].copy_from_slice(&0x34u16.to_le_bytes()); // preset_off
        rom[f + 26..f + 28].copy_from_slice(&1u16.to_le_bytes()); // preset_cnt
        // Waveform 0: 50% square
        rom[f + 0x20..f + 0x28].fill(0xff);
        rom[f + 0x28..f + 0x30].fill(0x00);
        // Env 0: attack at 0x38, release at 0x40
        rom[f + 0x30..f + 0x32].copy_from_slice(&0x38u16.to_le_bytes());
        rom[f + 0x32..f + 0x34].copy_from_slice(&0x40u16.to_le_bytes());
        // Preset 0: wave 0, env 1, lfo 0
        rom[f + 0x34..f + 0x38].copy_from_slice(&[0, 1, 0, 0]);
        // Attack env at 0x38: (4 ticks, 0xff), loop to 0x38
        rom[f + 0x38..f + 0x40].copy_from_slice(&[4, 0xff, 0, 0, 0x38, 0x00, 0, 0]);
        // Release env at 0x40: (2 ticks, 0x44), end
        rom[f + 0x40..f + 0x44].copy_from_slice(&[2, 0x44, 0, 0]);

        // Minimal FRMD song at 0x100 (len = 0x30 = 3 paragraphs)
        let m = 0x100;
        rom[m..m + 4].copy_from_slice(b"FRMD");
        rom[m + 4..m + 6].copy_from_slice(&3u16.to_le_bytes());
        rom[m + 8..m + 10].copy_from_slice(&150u16.to_le_bytes()); // 150 BPM
        rom[m + 12..m + 16].copy_from_slice(&[0, 1, 2, 3]);
        rom[m + 16..m + 18].copy_from_slice(&0x18u16.to_le_bytes()); // ch0 at +0x18
        // Ch0 stream: vol=0xff, preset 0, C4 (0x3c) dur 12 gate 10, E4 (0x40) dur 12 gate 10, stop
        let stream = [0x82, 0xff, 0x89, 0x00, 0x3c, 12, 10, 0x40, 12, 10, 0xfa];
        rom[m + 0x18..m + 0x18 + stream.len()].copy_from_slice(&stream);
        rom
    }

    #[test]
    fn soundil_discover_and_render_synthetic() {
        let rom = build_synthetic_soundil_rom();
        let disc = discover_soundil(&rom).expect("should discover synthetic SoundIL");
        assert_eq!(disc.tracks.len(), 1);
        assert_eq!(disc.tracks[0].bpm, 150);
        let wav = render_soundil_track_wav(&rom, &disc, 0, 2.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let samples = &wav[44..];
        let peak = samples
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 500, "expected audible PCM, got peak={peak}");
    }
}
