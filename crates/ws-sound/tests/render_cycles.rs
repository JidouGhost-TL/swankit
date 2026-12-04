//! Cycle-timed rendering on a synthetic ramp wave (sample = index & 15).
use ws_sound::render::{
    render_cycles, render_cycles_with_options, Action, CounterReload, CycleEvent, RenderOptions,
};
use ws_sound::WaveBank;

fn ramp() -> WaveBank {
    let mut bytes = [0u8; 64];
    for (k, byte) in bytes.iter_mut().take(16).enumerate() {
        *byte = ((2 * k as u8) & 15) | (((2 * k as u8 + 1) & 15) << 4);
    }
    WaveBank::decode(&bytes).unwrap()
}

fn events(change_at: u64) -> Vec<CycleEvent> {
    let w = |cycle, port, value| CycleEvent {
        cycle,
        action: Action::Write { port, value },
    };
    let divisor = 2048 - 100u16;
    let slow = 2048 - 1000u16;
    vec![
        CycleEvent {
            cycle: 0,
            action: Action::Waves(ramp()),
        },
        w(0, 0x91, 0x08),
        w(0, 0x88, 0x11),
        w(0, 0x80, divisor as u8),
        w(0, 0x81, (divisor >> 8) as u8),
        w(0, 0x90, 0x01),
        w(change_at, 0x80, slow as u8),
        w(change_at, 0x81, (slow >> 8) as u8),
    ]
}

fn levels(reload: CounterReload) -> Vec<i16> {
    let pcm = render_cycles(&events(250), 12, reload).unwrap();
    pcm.samples().iter().step_by(2).map(|s| s / 32).collect()
}

#[test]
fn steps_follow_exact_cycles_and_reload_rule() {
    // Period 100 from cycle 0: steps at 100 and 200 before the change at 250.
    // Remainder: 50 elapsed cycles carry into the 1000-cycle period (step at 1200).
    let remainder = levels(CounterReload::Remainder);
    assert_eq!(remainder[..3], [1, 2, 2]);
    assert_eq!(remainder[8], 2); // frame 8 ends at cycle 1152
    assert_eq!(remainder[9], 3); // frame 9 ends at cycle 1280
                                 // NextPeriod: the running 100-cycle period ends at 300, then 1000 cycles.
    let next = levels(CounterReload::NextPeriod);
    assert_eq!(next[..3], [1, 2, 3]);
    assert_eq!(next[9], 3);
    assert_eq!(next[10], 4); // frame 10 ends at cycle 1408 (step at 1300)
}

#[test]
fn unordered_events_are_rejected() {
    let mut list = events(250);
    list.swap(0, 7);
    assert!(render_cycles(&list, 4, CounterReload::Remainder).is_err());
}

fn square_wave_bank() -> WaveBank {
    let mut bytes = [0u8; 64];
    for ch in 0..4 {
        for i in 8..16 {
            bytes[ch * 16 + i] = 0xff;
        }
    }
    WaveBank::decode(&bytes).unwrap()
}

fn steady_tone_events(enable_ch0: bool, enable_ch1: bool) -> Vec<CycleEvent> {
    let w = |cycle, port, value| CycleEvent {
        cycle,
        action: Action::Write { port, value },
    };
    let mut ctrl = 0u8;
    if enable_ch0 {
        ctrl |= 0x01;
    }
    if enable_ch1 {
        ctrl |= 0x02;
    }
    let div0 = 2048 - 220u16;
    let div1 = 2048 - 330u16;
    vec![
        CycleEvent {
            cycle: 0,
            action: Action::Waves(square_wave_bank()),
        },
        w(0, 0x91, 0x08), // headphone enable
        w(0, 0x88, 0xff), // ch0 full L/R volume
        w(0, 0x89, 0xaa), // ch1 medium-high L/R volume
        w(0, 0x80, div0 as u8),
        w(0, 0x81, (div0 >> 8) as u8),
        w(0, 0x82, div1 as u8),
        w(0, 0x83, (div1 >> 8) as u8),
        w(0, 0x90, ctrl),
    ]
}

#[test]
fn dc_blocking_filter_removes_unipolar_positive_dc_offset() {
    let ev = steady_tone_events(true, false);
    let frames = 24_000; // 1.0 second

    let raw = render_cycles(&ev, frames, CounterReload::NextPeriod).unwrap();
    let raw_left: Vec<i16> = raw.samples().iter().step_by(2).copied().collect();
    let raw_mean: f64 = raw_left.iter().map(|&s| f64::from(s)).sum::<f64>() / raw_left.len() as f64;
    assert!(
        raw_mean > 3000.0,
        "raw unipolar PSG output should have large positive DC offset, got mean={raw_mean}"
    );
    assert!(raw_left.iter().all(|&s| s >= 0));

    let filtered = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions::preview(),
    )
    .unwrap();
    let filt_left: Vec<i16> = filtered.samples().iter().step_by(2).copied().collect();
    let filt_mean: f64 =
        filt_left.iter().map(|&s| f64::from(s)).sum::<f64>() / filt_left.len() as f64;
    let filt_min = filt_left.iter().copied().min().unwrap_or(0);
    let filt_max = filt_left.iter().copied().max().unwrap_or(0);

    assert!(
        filt_mean.abs() < 50.0,
        "DC-blocked output mean should be near 0.0, got mean={filt_mean}"
    );
    assert!(
        filt_min < -2000 && filt_max > 2000,
        "DC-blocked output should swing symmetrically around 0, got [{filt_min}, {filt_max}]"
    );
}

#[test]
fn fade_out_tail_approaches_zero_smoothly() {
    let ev = steady_tone_events(true, false);
    let frames = 24_000; // 1.0 second
    let opts = RenderOptions {
        dc_block: true,
        fade_out_seconds: 0.25,
        channel_mask: 0x0F,
    };
    let pcm = render_cycles_with_options(&ev, frames, CounterReload::NextPeriod, opts).unwrap();
    let samples = pcm.samples();

    // First half is unfaded and loud.
    let mid_peak = samples[..frames]
        .iter()
        .map(|s| s.unsigned_abs())
        .max()
        .unwrap_or(0);
    assert!(mid_peak > 2000, "expected loud body, got peak={mid_peak}");

    // Last 50 frames (100 interleaved samples) should be near zero.
    let tail_peak = samples[samples.len() - 100..]
        .iter()
        .map(|s| s.unsigned_abs())
        .max()
        .unwrap_or(0);
    assert!(
        tail_peak < 150,
        "expected fade-out tail near 0, got tail_peak={tail_peak}"
    );

    // Final stereo frame must be exactly zero.
    assert_eq!(&samples[samples.len() - 2..], &[0, 0]);
}

#[test]
fn channel_mask_mutes_and_solos_individual_channels() {
    let ev = steady_tone_events(true, true);
    let frames = 4_800;

    let muted_all = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions {
            dc_block: true,
            fade_out_seconds: 0.0,
            channel_mask: 0x00,
        },
    )
    .unwrap();
    assert!(muted_all.samples().iter().all(|&s| s == 0));

    let muted_inactive = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions {
            dc_block: true,
            fade_out_seconds: 0.0,
            channel_mask: 0x04, // only Ch2 enabled, but only Ch0 & Ch1 play
        },
    )
    .unwrap();
    assert!(muted_inactive.samples().iter().all(|&s| s == 0));

    let ch0_only = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions {
            dc_block: true,
            fade_out_seconds: 0.0,
            channel_mask: 0x01,
        },
    )
    .unwrap();
    let ch1_only = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions {
            dc_block: true,
            fade_out_seconds: 0.0,
            channel_mask: 0x02,
        },
    )
    .unwrap();
    let both = render_cycles_with_options(
        &ev,
        frames,
        CounterReload::NextPeriod,
        RenderOptions {
            dc_block: true,
            fade_out_seconds: 0.0,
            channel_mask: 0x03,
        },
    )
    .unwrap();

    let peak = |s: &[i16]| s.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    assert!(peak(ch0_only.samples()) > 1000);
    assert!(peak(ch1_only.samples()) > 1000);
    assert_ne!(ch0_only.samples(), ch1_only.samples());
    assert_ne!(ch0_only.samples(), both.samples());
    assert_ne!(ch1_only.samples(), both.samples());
}
