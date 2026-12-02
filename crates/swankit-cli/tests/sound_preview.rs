#![forbid(unsafe_code)]

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "swankit-sound-preview-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn path(&self, n: &str) -> String {
        self.0.join(n).to_str().unwrap().to_owned()
    }
    fn put(&self, n: &str, b: &[u8]) -> String {
        let p = self.path(n);
        fs::write(&p, b).unwrap();
        p
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_swankit"))
        .args(args)
        .env_remove("FORMATKIT_CORPUS_DIR")
        .env_remove("FORMATKIT_CORPUS_REQUIRED")
        .env_remove("FORMATKIT_CORPUS_WRITE")
        .env_remove("FORMATKIT_CORPUS_RUNNER_LOCKED")
        .output()
        .unwrap()
}

/// Minimal synthetic ROM containing a valid `ws.sound.music-chunk` table block
/// and one playable 4-channel `'MUSIC   '` chunk.
fn synthetic_music_chunk_rom() -> Vec<u8> {
    const PITCH_TABLE_PREFIX: [u8; 16] = [
        0x3c, 0x02, 0x91, 0x02, 0xdd, 0x02, 0x22, 0x03, 0x6e, 0x03, 0xb1, 0x03, 0xed, 0x03, 0x23,
        0x04,
    ];
    const PAN_LEFT_PREFIX: [u8; 16] = [
        32, 32, 31, 31, 30, 30, 29, 29, 28, 28, 27, 27, 26, 26, 25, 24,
    ];
    const PAN_LEFT_REL: usize = 0x0c0;
    const PAN_RIGHT_REL: usize = 0x0e0;
    const WAVE_TABLE_REL: usize = 0x100;
    const ENV_TABLE_REL: usize = 0x300;
    const REL_TABLE_REL: usize = 0x700;

    let mut rom = vec![0u8; 0x4000];
    let pt = 0x1000usize;

    rom[pt..pt + 16].copy_from_slice(&PITCH_TABLE_PREFIX);
    for i in 8..96usize {
        let period = (0x0440 + i * 4).min(0x07f0) as u16;
        rom[pt + i * 2..pt + i * 2 + 2].copy_from_slice(&period.to_le_bytes());
    }
    rom[pt + PAN_LEFT_REL..pt + PAN_LEFT_REL + 16].copy_from_slice(&PAN_LEFT_PREFIX);
    rom[pt + PAN_LEFT_REL + 16..pt + PAN_LEFT_REL + 32].fill(24);
    rom[pt + PAN_RIGHT_REL..pt + PAN_RIGHT_REL + 32].fill(24);
    rom[pt + WAVE_TABLE_REL..pt + WAVE_TABLE_REL + 8].fill(0x00);
    rom[pt + WAVE_TABLE_REL + 8..pt + WAVE_TABLE_REL + 16].fill(0xff);
    rom[pt + ENV_TABLE_REL..pt + ENV_TABLE_REL + 30].fill(0xff);
    rom[pt + REL_TABLE_REL..pt + REL_TABLE_REL + 30].fill(0x00);

    let c = 0x2000usize;
    rom[c..c + 8].copy_from_slice(b"MUSIC   ");
    let ch0 = [
        0xd0u8, 0x5e, 0xad, 0x02, 0xb0, 0x0f, 0xb2, 0x10, 0x02, 0x32, 0x56, 0xa8,
    ];
    let ch_end = [0xa8u8];
    let ch0_off = 0x18usize;
    let ch1_off = ch0_off + ch0.len();
    let ch2_off = ch1_off + 1;
    let ch3_off = ch2_off + 1;
    let chunk_size = ch3_off + 1;

    rom[c + 8..c + 10].copy_from_slice(&(chunk_size as u16).to_le_bytes());
    rom[c + 10] = 4;
    rom[c + 11] = 1;
    rom[c + 12] = 0x7f;
    rom[c + 0x10..c + 0x12].copy_from_slice(&((ch0_off - 0x10) as u16).to_le_bytes());
    rom[c + 0x12..c + 0x14].copy_from_slice(&((ch1_off - 0x12) as u16).to_le_bytes());
    rom[c + 0x14..c + 0x16].copy_from_slice(&((ch2_off - 0x14) as u16).to_le_bytes());
    rom[c + 0x16..c + 0x18].copy_from_slice(&((ch3_off - 0x16) as u16).to_le_bytes());

    rom[c + ch0_off..c + ch0_off + ch0.len()].copy_from_slice(&ch0);
    rom[c + ch1_off..c + ch1_off + 1].copy_from_slice(&ch_end);
    rom[c + ch2_off..c + ch2_off + 1].copy_from_slice(&ch_end);
    rom[c + ch3_off..c + ch3_off + 1].copy_from_slice(&ch_end);

    rom
}

#[test]
fn sound_list_and_render_synthetic_music_chunk() {
    let fixture = Fixture::new();
    let rom_path = fixture.put("music-chunk.ws", &synthetic_music_chunk_rom());

    // 1. sound list --json
    let list_json_out = command(&["sound", "list", "--rom", &rom_path, "--json"]);
    assert!(
        list_json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_json_out.stderr)
    );
    let disc: Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    assert_eq!(disc["driver"], "ws.sound.music-chunk");
    assert!(disc["driver_label"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(disc["segment_file_offset"], 0x1000);
    assert!(disc["data_segment"].is_u64());
    let tracks = disc["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["index"], 0);
    assert!(tracks[0]["name"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(tracks[0]["offset"], 0x2000);
    assert!(tracks[0]["first_track"].is_u64());
    assert!(tracks[0]["track_count"].is_u64());
    assert!(tracks[0]["channels"].is_array());
    assert!(tracks[0]["estimated_seconds"].is_f64());
    assert!(tracks[0]["kind"].as_str().is_some_and(|s| !s.is_empty()));

    // 2. sound list (human-readable)
    let list_text_out = command(&["sound", "list", "--rom", &rom_path]);
    assert!(
        list_text_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_text_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&list_text_out.stdout);
    assert!(stdout.contains("ws.sound.music-chunk"), "stdout: {stdout}");
    assert!(stdout.contains("1 track(s)"), "stdout: {stdout}");

    // 3. sound render --out-wav ... --json
    let out_wav = fixture.path("track0.wav");
    let render_out = command(&[
        "sound",
        "render",
        "--rom",
        &rom_path,
        "--track",
        "0",
        "--seconds",
        "2.0",
        "--out-wav",
        &out_wav,
        "--json",
    ]);
    assert!(
        render_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&render_out.stderr)
    );
    let render_json: Value = serde_json::from_slice(&render_out.stdout).unwrap();
    assert_eq!(render_json["ok"], true);
    assert_eq!(render_json["track"], 0);
    assert_eq!(render_json["seconds"], 2.0);
    assert_eq!(render_json["out_wav"], out_wav);
    let wav = fs::read(&out_wav).unwrap();
    assert_eq!(render_json["bytes"], wav.len());
    assert!(wav.len() > 44);
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    let peak = wav[44..]
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
        .max()
        .unwrap_or(0);
    assert!(peak > 500, "expected audible WAV output, got peak={peak}");

    // 4. Overwrite refused without --force, allowed with --force
    let no_force = command(&[
        "sound",
        "render",
        "--rom",
        &rom_path,
        "--track",
        "0",
        "--seconds",
        "2.0",
        "--out-wav",
        &out_wav,
        "--json",
    ]);
    assert!(!no_force.status.success());
    let err_json: Value = serde_json::from_slice(&no_force.stderr).unwrap();
    assert!(
        err_json["error"]
            .as_str()
            .is_some_and(|s| s.contains("--force")),
        "stderr: {}",
        String::from_utf8_lossy(&no_force.stderr)
    );

    let with_force = command(&[
        "sound",
        "render",
        "--rom",
        &rom_path,
        "--track",
        "0",
        "--seconds",
        "1.5",
        "--out-wav",
        &out_wav,
        "--force",
    ]);
    assert!(
        with_force.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&with_force.stderr)
    );
}

#[test]
fn sound_list_and_render_error_handling_and_help() {
    let fixture = Fixture::new();
    let empty_rom = fixture.put("empty.ws", &vec![0u8; 0x2000]);

    // Unsupported ROM exits non-zero and prints JSON {"error": ...} in --json mode.
    let bad_list = command(&["sound", "list", "--rom", &empty_rom, "--json"]);
    assert!(!bad_list.status.success());
    let err_json: Value = serde_json::from_slice(&bad_list.stderr).unwrap();
    assert!(err_json["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Invalid --seconds fails cleanly.
    let rom_path = fixture.put("music-chunk.ws", &synthetic_music_chunk_rom());
    let bad_secs = command(&[
        "sound",
        "render",
        "--rom",
        &rom_path,
        "--track",
        "0",
        "--seconds",
        "-1",
        "--out-wav",
        &fixture.path("bad.wav"),
        "--json",
    ]);
    assert!(!bad_secs.status.success());
    let bad_secs_json: Value = serde_json::from_slice(&bad_secs.stderr).unwrap();
    assert!(bad_secs_json["error"].as_str().is_some());

    // Help paths work for sound, sound list, and sound render.
    for args in [
        &["sound", "--help"][..],
        &["sound", "list", "--help"][..],
        &["sound", "render", "--help"][..],
    ] {
        let out = command(args);
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("swankit sound list"));
        assert!(text.contains("swankit sound render"));
    }
}
