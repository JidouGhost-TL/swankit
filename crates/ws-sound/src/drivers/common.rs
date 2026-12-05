//! Shared low-level helpers and bounded PSG event sink used across sound drivers.

use crate::hardware::{CPU_HZ, OUTPUT_HZ};
use crate::preview::{clamp_render_seconds, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS};
use crate::render::{
    postprocess_stereo_pcm, render_cycles_with_options, Action, CounterReload, CycleEvent,
    RenderOptions, MAX_FRAMES,
};
use crate::WaveBank;
use formatkit_core::{Error, Pcm, Result};
use std::cell::Cell;

/// Default automatic fade-out duration (in seconds) applied to long preview
/// tracks (`>= 10s`) that run all the way to `max_seconds`.
pub const AUTO_FADE_OUT_SECONDS: f32 = 2.0;
/// Minimum clamped `max_seconds` threshold for automatic fade-out.
pub const AUTO_FADE_MIN_SECONDS: f32 = 10.0;

#[derive(Debug, Clone, Copy)]
pub(crate) struct RenderContext {
    pub(crate) options: RenderOptions,
    pub(crate) auto_fade: bool,
    pub(crate) max_seconds: f32,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            options: RenderOptions::preview(),
            auto_fade: false,
            max_seconds: 0.0,
        }
    }
}

thread_local! {
    static ACTIVE_RENDER_CTX: Cell<RenderContext> = Cell::new(RenderContext::default());
}

struct RenderContextGuard {
    prev: RenderContext,
}

impl Drop for RenderContextGuard {
    fn drop(&mut self) {
        ACTIVE_RENDER_CTX.with(|c| c.set(self.prev));
    }
}

/// Run `f` with `ctx` active for all driver WAV renders on the current thread,
/// restoring the previous context on normal or error return.
pub(crate) fn with_render_context<T>(ctx: RenderContext, f: impl FnOnce() -> T) -> T {
    let prev = ACTIVE_RENDER_CTX.with(|c| c.replace(ctx));
    let _guard = RenderContextGuard { prev };
    f()
}

fn resolve_render_options(frames: usize) -> RenderOptions {
    let ctx = ACTIVE_RENDER_CTX.with(Cell::get);
    let mut opts = ctx.options;
    if ctx.auto_fade && ctx.max_seconds >= AUTO_FADE_MIN_SECONDS {
        let rendered_seconds = frames as f32 / OUTPUT_HZ as f32;
        if rendered_seconds >= ctx.max_seconds - 0.5 {
            opts.fade_out_seconds = AUTO_FADE_OUT_SECONDS;
        }
    }
    opts
}

/// Maximum cycle events buffered during bounded preview synthesis (keeps WASM32 peak RAM low).
pub const PREVIEW_MAX_EVENTS: usize = 250_000;

/// Default 50% duty square wave (16 packed 4-bit nibbles = 32 samples).
pub(crate) const DEFAULT_SQUARE_WAVE: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

/// Read a little-endian `u16` at `off` in `buf`, returning `None` if out of bounds.
#[inline]
pub(crate) fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let bytes = buf.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Find the first index of `needle` inside `haystack`.
#[inline]
pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Convert a WonderSwan linear ROM segment (`0x4000..=0xFFFF`) to its file offset.
#[inline]
pub(crate) fn linear_seg_to_file_offset(rom_len: usize, seg: u16) -> Option<usize> {
    if seg < 0x4000 {
        return None;
    }
    let tail = (0x10000usize - usize::from(seg)) << 4;
    rom_len.checked_sub(tail).filter(|&off| off < rom_len)
}

/// Convert a WonderSwan linear `seg:off` far pointer into a ROM file offset.
#[inline]
pub(crate) fn seg_off_to_rom(rom_len: usize, seg: u16, off: u16) -> Option<usize> {
    let lin = ((u32::from(seg) << 4).wrapping_add(u32::from(off))) & 0x000f_ffff;
    if lin < 0x40000 {
        return None;
    }
    let from_end = 0x100000usize.checked_sub(lin as usize)?;
    rom_len.checked_sub(from_end).filter(|&pos| pos < rom_len)
}

/// Convert a caller-supplied duration in seconds to a bounded VBlank tick count.
#[inline]
pub(crate) fn vblank_max_ticks(seconds: f32) -> usize {
    let clamped = clamp_render_seconds(seconds);
    (((f64::from(clamped) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64).round() as usize)
        .clamp(1, 20_000)
}

/// Render a completed `CycleEvent` stream to a 16-bit stereo 24 kHz WAV buffer,
/// explicitly dropping `events` before allocating the WAV output buffer.
pub(crate) fn render_events_to_wav(
    events: Vec<CycleEvent>,
    total_cycles: u64,
) -> Result<Vec<u8>> {
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let frames = usize::try_from(total_cycles / 128)
        .map_err(|_| Error::Malformed("WAV frame count overflow".into()))?
        .clamp(1, max_allowed_frames);
    let options = resolve_render_options(frames);
    let pcm = render_cycles_with_options(&events, frames, CounterReload::NextPeriod, options)?;
    drop(events);
    formatkit_audio::encode_wav_pcm(&pcm)
}

/// Apply active channel mask, DC blocker, and fade-out options to directly
/// synthesized interleaved 24 kHz stereo PCM samples and encode to WAV.
pub(crate) fn finish_stereo_pcm_wav(mut samples: Vec<i16>, channel_bit: u8) -> Result<Vec<u8>> {
    let frames = samples.len() / 2;
    let options = resolve_render_options(frames);
    if options.channel_mask & channel_bit == 0 {
        samples.fill(0);
    } else {
        postprocess_stereo_pcm(&mut samples, options);
    }
    let pcm = Pcm::try_interleaved(OUTPUT_HZ, 2, samples)?;
    formatkit_audio::encode_wav_pcm(&pcm)
}

/// Bounded PSG hardware-write collector shared by preview synthesizers.
pub(crate) struct PsgEventSink {
    pub(crate) wave_ram: [u8; 64],
    pub(crate) snd_ctrl: u8,
    pub(crate) events: Vec<CycleEvent>,
}

#[allow(dead_code)]
impl PsgEventSink {
    /// Create a new sink pre-populated with four square waves and an empty event buffer.
    pub(crate) fn new() -> Self {
        let mut wave_ram = [0u8; 64];
        for ch in 0..4 {
            wave_ram[ch * 16..(ch + 1) * 16].copy_from_slice(&DEFAULT_SQUARE_WAVE);
        }
        Self {
            wave_ram,
            snd_ctrl: 0x0f,
            events: Vec::with_capacity(4096),
        }
    }

    /// True once the preview event cap has been reached.
    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.events.len() >= PREVIEW_MAX_EVENTS
    }

    /// Record a hardware sound-port write if under the event cap.
    #[inline]
    pub(crate) fn write_port(&mut self, cycle: u64, port: u8, val: u8) {
        if port == 0x90 {
            self.snd_ctrl = val;
        }
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Write { port, value: val },
            });
        }
    }

    /// Write an 11-bit PSG pitch divisor for hardware channel `ch` (`0..=3`).
    #[inline]
    pub(crate) fn write_pitch(&mut self, cycle: u64, ch: u8, period: u16) {
        let p = period & 0x07ff;
        let base = 0x80 + (ch & 3) * 2;
        self.write_port(cycle, base, p as u8);
        self.write_port(cycle, base + 1, (p >> 8) as u8);
    }

    /// Update channel `ch`'s 16-byte waveform in wave RAM and emit a wave-bank event if changed.
    pub(crate) fn load_wave(&mut self, cycle: u64, ch: u8, bytes: &[u8; 16]) {
        let base = usize::from(ch & 3) * 16;
        if self.wave_ram[base..base + 16] != *bytes {
            self.wave_ram[base..base + 16].copy_from_slice(bytes);
            self.push_waves(cycle);
        }
    }

    /// Emit the current 64-byte wave RAM snapshot if under the event cap.
    pub(crate) fn push_waves(&mut self, cycle: u64) {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            if let Ok(bank) = WaveBank::decode(&self.wave_ram) {
                self.events.push(CycleEvent {
                    cycle,
                    action: Action::Waves(bank),
                });
            }
        }
    }

    /// Synthesize buffered events into a 16-bit stereo 24 kHz WAV buffer,
    /// explicitly dropping `self` (including `events`) before WAV encoding.
    pub(crate) fn finish_wav(self, total_cycles: u64) -> Result<Vec<u8>> {
        let events = self.events;
        render_events_to_wav(events, total_cycles)
    }
}
