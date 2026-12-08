//! Synthetic tests for deterministic static SDK link-table discovery.
use ws_sound::drivers::{
    sdk_discover::{discover_sdk_link, BankTableMode, FetchVariant},
    sdk_driver::{MuteTail, SdkGlobals, SdkLink},
};

/// Assemble a minimal synthetic 64 KiB ROM segment containing the standard SDK
/// x86 instruction patterns with caller-chosen linked addresses.
fn build_synthetic_sdk_rom(
    link: &SdkLink,
    data_segment: u16,
    short_jumps: bool,
    xor_taken: bool,
) -> Vec<u8> {
    let mut rom = vec![0x90u8; 0x10000];
    let mut p = 0x0100usize;
    let put = |buf: &mut [u8], pos: &mut usize, bytes: &[u8]| {
        buf[*pos..*pos + bytes.len()].copy_from_slice(bytes);
        *pos += bytes.len();
    };
    let put16 = |buf: &mut [u8], pos: &mut usize, val: u16| {
        buf[*pos..*pos + 2].copy_from_slice(&val.to_le_bytes());
        *pos += 2;
    };

    // 1. Play loop at 0x0100
    put(&mut rom, &mut p, &[0x51, 0xa3]);
    put16(&mut rom, &mut p, link.globals.play_index);
    put(&mut rom, &mut p, &[0xbf]);
    put16(&mut rom, &mut p, link.track_table);
    put(
        &mut rom,
        &mut p,
        &[0xd1, 0xe0, 0x8b, 0xc8, 0xd1, 0xe0, 0x03, 0xc1, 0x03, 0xf8],
    );

    // 2. Tick output-route head at 0x0200
    p = 0x0200;
    put(&mut rom, &mut p, &[0xe4, 0x91, 0x3a, 0x06]);
    put16(&mut rom, &mut p, link.globals.route_last);
    put(&mut rom, &mut p, &[0x74, 0x10, 0xa2]);
    put16(&mut rom, &mut p, link.globals.route_last);
    put(&mut rom, &mut p, &[0xa8, 0x80, 0x90, 0x90]);

    // Tick scan setup
    put(&mut rom, &mut p, &[0xa0]);
    put16(&mut rom, &mut p, link.globals.first_track);
    put(&mut rom, &mut p, &[0xa2]);
    put16(&mut rom, &mut p, link.globals.track_index);
    if xor_taken {
        put(&mut rom, &mut p, &[0x33, 0xc0, 0xa2]);
        put16(&mut rom, &mut p, link.globals.taken_mask);
    } else {
        put(&mut rom, &mut p, &[0xc6, 0x06]);
        put16(&mut rom, &mut p, link.globals.taken_mask);
        put(&mut rom, &mut p, &[0x00]);
    }
    put(&mut rom, &mut p, &[0xfe, 0x06]);
    put16(&mut rom, &mut p, link.globals.phase_counter);
    put(&mut rom, &mut p, &[0xbe]);
    put16(&mut rom, &mut p, link.slots);

    // Channel index + channel bits
    put(
        &mut rom,
        &mut p,
        &[0x8a, 0x4c, 0x02, 0x80, 0xe1, 0x03, 0x88, 0x0e],
    );
    put16(&mut rom, &mut p, link.globals.channel_index);
    put(
        &mut rom,
        &mut p,
        &[
            0xfe, 0xc1, 0xb0, 0x88, 0xd0, 0xc0, 0xfe, 0xc9, 0x75, 0xfa, 0xa2,
        ],
    );
    put16(&mut rom, &mut p, link.globals.channel_bits);

    // Vibrato table
    put(&mut rom, &mut p, &[0xbb]);
    put16(&mut rom, &mut p, link.vibrato_table);
    put(
        &mut rom,
        &mut p,
        &[
            0x03, 0xd8, 0x8b, 0x54, 0x10, 0x2e, 0x8a, 0x07, 0x98, 0x03, 0xc2, 0xba, 0x80, 0x00,
        ],
    );

    // Envelope groups + envelope volumes
    put(&mut rom, &mut p, &[0xbf]);
    put16(&mut rom, &mut p, link.envelope_groups);
    put(
        &mut rom,
        &mut p,
        &[
            0x83, 0xef, 0x10, 0x03, 0xf8, 0x8a, 0x64, 0x08, 0x2e, 0x8a, 0x05, 0x24, 0xf0, 0x0a,
            0xc4, 0xbf,
        ],
    );
    put16(&mut rom, &mut p, link.envelope_volumes);
    put(
        &mut rom,
        &mut p,
        &[0x32, 0xe4, 0x03, 0xf8, 0x2e, 0x8a, 0x05, 0x88, 0x44, 0x26],
    );

    // Mute check (rel8 = +2 -> right after jb)
    put(
        &mut rom,
        &mut p,
        &[0xe5, 0x84, 0x3d, 0x96, 0x00, 0x72, 0x02, 0x90, 0x90],
    );
    match link.mute_tail {
        MuteTail::SavedPointer => put(&mut rom, &mut p, &[0x5e]),
        MuteTail::LivePointer => put(&mut rom, &mut p, &[0xb8, 0x00, 0x00]),
        MuteTail::None => {}
    }

    // Slot stride
    put(
        &mut rom,
        &mut p,
        &[0x83, 0xc6, link.slot_stride as u8, 0xfe, 0x06],
    );
    put16(&mut rom, &mut p, link.globals.track_index);
    put(&mut rom, &mut p, &[0x80, 0x3e]);
    put16(&mut rom, &mut p, link.globals.track_index);
    put(&mut rom, &mut p, &[0x08]);

    // Control merge + deferred parameter apply
    put(&mut rom, &mut p, &[0xe4, 0x90, 0x8a, 0x26]);
    put16(&mut rom, &mut p, link.globals.control_shadow);
    put(
        &mut rom,
        &mut p,
        &[0x80, 0xe4, 0x0f, 0x0a, 0xc4, 0x80, 0x3e],
    );
    put16(&mut rom, &mut p, link.globals.voice_active);
    put(
        &mut rom,
        &mut p,
        &[0x00, 0x74, 0x02, 0x0c, 0x22, 0xe6, 0x90, 0xa0],
    );
    put16(&mut rom, &mut p, link.globals.expired_mask);
    put(&mut rom, &mut p, &[0x22, 0x06]);
    put16(&mut rom, &mut p, link.globals.deferred_mask);
    put(&mut rom, &mut p, &[0x74, 0x10, 0xbb]);
    put16(&mut rom, &mut p, link.deferred_target);
    put(&mut rom, &mut p, &[0x8a, 0x26]);
    put16(&mut rom, &mut p, link.globals.deferred_value);

    // 3. Fetch prefix at 0x0480..0x0580
    p = 0x0480;
    put(&mut rom, &mut p, &[0x32, 0xe4, 0xbb]);
    put16(&mut rom, &mut p, link.pitch_table);
    put(&mut rom, &mut p, &[0x03, 0xd8, 0x2e, 0x8b, 0x1f]);

    put(&mut rom, &mut p, &[0xbf]);
    put16(&mut rom, &mut p, link.wave_shadow);
    put(&mut rom, &mut p, &[0x8a, 0x0e]);
    put16(&mut rom, &mut p, link.globals.channel_index);
    put(
        &mut rom,
        &mut p,
        &[
            0x32, 0xed, 0x03, 0xf9, 0x8a, 0x44, 0x25, 0x3a, 0x05, 0x74, 0x10, 0x88, 0x05, 0x32,
            0xe4, 0x56, 0xbe,
        ],
    );
    put16(&mut rom, &mut p, link.wave_bank);
    put(&mut rom, &mut p, &[0x32, 0xe4, 0x03, 0xf0, 0xbf]);
    put16(&mut rom, &mut p, link.wave_ram);

    put(
        &mut rom,
        &mut p,
        &[0xe6, 0x8d, 0x8a, 0xc4, 0x25, 0x0f, 0x00, 0x48, 0xbe],
    );
    put16(&mut rom, &mut p, link.sweep_table);
    put(
        &mut rom,
        &mut p,
        &[0x03, 0xf0, 0x2e, 0x8a, 0x04, 0xe6, 0x8c],
    );

    // Voice clear / start far calls pointing to 0x0900 / 0x0920
    put(&mut rom, &mut p, &[0x9a]);
    put16(&mut rom, &mut p, 0x0900);
    put16(&mut rom, &mut p, data_segment);
    put(
        &mut rom,
        &mut p,
        &[0x8a, 0xc8, 0x32, 0xed, 0x8a, 0x44, 0x0c, 0x32, 0xe4, 0x9a],
    );
    put16(&mut rom, &mut p, 0x0920);
    put16(&mut rom, &mut p, data_segment);
    put(&mut rom, &mut p, &[0xc3]);

    // 4. Fetch entry at 0x0580
    p = 0x0580;
    put(
        &mut rom,
        &mut p,
        &[0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xb8],
    );
    put16(&mut rom, &mut p, data_segment);
    put(
        &mut rom,
        &mut p,
        &[0x8e, 0xc0, 0xff, 0x04, 0x26, 0x8a, 0x07, 0x43],
    );
    // 8 bytes of dispatch + jump opcode at fetch+26
    put(
        &mut rom,
        &mut p,
        &[0x3c, 0xd0, 0x73, 0x05, 0x3c, 0xb0, 0x72, 0x03],
    );
    put(&mut rom, &mut p, &[if short_jumps { 0xeb } else { 0xe9 }]);

    // 5. clear_voice at 0x0900
    p = 0x0900;
    put(&mut rom, &mut p, &[0xc6, 0x06]);
    put16(&mut rom, &mut p, link.globals.voice_active);
    put(&mut rom, &mut p, &[0x00, 0xc7, 0x06]);
    put16(&mut rom, &mut p, link.voice_state);
    put(&mut rom, &mut p, &[0x00, 0x00, 0xcb]);

    // 6. start_voice at 0x0920
    if let Some(vt) = link.voice_table {
        p = 0x0920;
        put(&mut rom, &mut p, &[0xbb]);
        put16(&mut rom, &mut p, vt);
        put(&mut rom, &mut p, &[0xa1]);
        put16(&mut rom, &mut p, link.voice_state);
        put(
            &mut rom,
            &mut p,
            &[0xc1, 0xe0, 0x03, 0x03, 0xd8, 0x2e, 0x8b, 0x07, 0xcb],
        );
    }

    rom
}

fn sample_link(mute_tail: MuteTail, voice_table: Option<u16>) -> SdkLink {
    SdkLink {
        slots: 0x0400,
        slot_stride: 42,
        globals: SdkGlobals {
            taken_mask: 0x0550,
            control_shadow: 0x0551,
            channel_index: 0x0552,
            channel_bits: 0x0553,
            phase_counter: 0x0554,
            track_index: 0x0555,
            deferred_mask: 0x0558,
            deferred_value: 0x0559,
            expired_mask: 0x055a,
            first_track: 0x055b,
            route_last: 0x055d,
            voice_active: 0x055e,
            play_index: 0x0556,
        },
        wave_shadow: 0x0569,
        wave_ram: 0x0100,
        deferred_target: 0x0406,
        pitch_table: 0x0800,
        wave_bank: 0x0b00,
        envelope_groups: 0x0c00,
        envelope_volumes: 0x0830,
        vibrato_table: 0x0930,
        sweep_table: 0x0af1,
        track_table: 0x0d00,
        voice_state: 0x055f,
        voice_table,
        envelope_group_table: None,
        extended_opcodes: false,
        branch_selector: None,
        inline_sweep: false,
        merge_voice_active: true,
        wave_index_unshifted: false,
        packed_envelope_volumes: false,
        mute_tail,
    }
}

#[test]
fn discovers_near_jump_saved_pointer_sdk_link() {
    let expected = sample_link(MuteTail::SavedPointer, Some(0x5442));
    let rom = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    let disc = discover_sdk_link(&rom).unwrap();
    assert_eq!(disc.segment_file_offset, 0);
    assert_eq!(disc.data_segment, 0xf000);
    assert_eq!(disc.fetch_variant, FetchVariant::NearJumps);
    assert_eq!(disc.link, expected);
    assert_eq!(disc.clear_voice_offset, Some(0x0900));
    assert_eq!(disc.start_voice_offset, Some(0x0920));
}

#[test]
fn discovers_short_jump_live_pointer_xor_taken_sdk_link() {
    let expected = sample_link(MuteTail::LivePointer, None);
    let rom = build_synthetic_sdk_rom(&expected, 0xe000, true, true);
    let disc = discover_sdk_link(&rom).unwrap();
    assert_eq!(disc.fetch_variant, FetchVariant::ShortJumps);
    assert_eq!(disc.link, expected);
}

#[test]
fn rejects_non_sdk_and_empty_roms_without_panicking() {
    assert!(discover_sdk_link(&[]).is_err());
    assert!(discover_sdk_link(&[0u8; 64]).is_err());
    assert!(discover_sdk_link(&[0x90u8; 0x10000]).is_err());
}

#[test]
fn discovers_inline_sweep_and_no_mute_tail_variant() {
    let mut expected = sample_link(MuteTail::None, Some(0x5442));
    expected.inline_sweep = true;
    expected.sweep_table = 0;
    let mut rom = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    // Remove mute check (IN AX,84h; CMP AX,96h; JB)
    let mute_pat = [0xe5, 0x84, 0x3d, 0x96, 0x00, 0x72];
    let mp = rom
        .windows(mute_pat.len())
        .position(|w| w == mute_pat)
        .unwrap();
    rom[mp..mp + 9].fill(0x90);
    // Replace table sweep with inline sign-magnitude sweep
    let sw_pat = [0xe6, 0x8d, 0x8a, 0xc4, 0x25, 0x0f, 0x00, 0x48, 0xbe];
    let sp = rom.windows(sw_pat.len()).position(|w| w == sw_pat).unwrap();
    let inline = [
        0xe6, 0x8d, 0x8a, 0xc4, 0x24, 0x07, 0xf6, 0xc4, 0x08, 0x74, 0x02, 0xf6, 0xd8, 0xe6, 0x8c,
        0x90, 0x90, 0x90,
    ];
    rom[sp..sp + inline.len()].copy_from_slice(&inline);

    let disc = discover_sdk_link(&rom).unwrap();
    assert_eq!(disc.link, expected);
    assert!(disc.link.inline_sweep);
    assert_eq!(disc.link.mute_tail, MuteTail::None);
}

#[test]
fn discovers_jump_table_indirect_envelope_and_no_voice_merge_variant() {
    let mut expected = sample_link(MuteTail::LivePointer, Some(0x5442));
    expected.envelope_group_table = Some(0x0c40);
    expected.envelope_groups = 0x0c50;
    expected.extended_opcodes = true;
    expected.merge_voice_active = false;
    let mut rom = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    // Populate bank-0 pointer at envelope_group_table
    rom[0x0c40..0x0c42].copy_from_slice(&0x0c50u16.to_le_bytes());

    // Patch indirect envelope lookup into tick window (replacing direct ENV_PAT)
    let env_pat = [0xbf, 0x50, 0x0c, 0x83, 0xef, 0x10];
    let ep = rom
        .windows(env_pat.len())
        .position(|w| w == env_pat)
        .unwrap();
    let mut ind = vec![
        0x50, 0xbf, 0x40, 0x0c, 0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0x8a, 0x44, 0x15, 0xd0, 0xe0, 0x32,
        0xe4, 0x03, 0xf8, 0x26, 0x8b, 0x3d, 0x83, 0xef, 0x10, 0x58, 0x03, 0xf8, 0x8a, 0x64, 0x08,
        0x2e, 0x8a, 0x05, 0x24, 0xf0, 0x0a, 0xc4, 0xbf, 0x30, 0x08, 0x32, 0xe4, 0x03, 0xf8, 0x2e,
        0x8a, 0x05, 0x88, 0x44, 0x26,
    ];
    // Append voice_active tick guard right after indirect envelope
    ind.extend_from_slice(&[
        0x80, 0x3e, 0x52, 0x05, 0x01, 0x75, 0x07, 0xf6, 0x06, 0x5e, 0x05, 0xff,
    ]);
    let mut p = ep;
    rom[p..p + ind.len()].copy_from_slice(&ind);
    p += ind.len();
    let mute = [
        0xe5, 0x84, 0x3d, 0x96, 0x00, 0x72, 0x02, 0x90, 0x90, 0xb8, 0x00, 0x00,
    ];
    rom[p..p + mute.len()].copy_from_slice(&mute);
    p += mute.len();
    let stride = [
        0x83, 0xc6, 42, 0xfe, 0x06, 0x55, 0x05, 0x80, 0x3e, 0x55, 0x05, 0x08,
    ];
    rom[p..p + stride.len()].copy_from_slice(&stride);
    p += stride.len();
    let ctrl_nv = [
        0xe4, 0x90, 0x8a, 0x26, 0x51, 0x05, 0x80, 0xe4, 0x0f, 0x0a, 0xc4, 0xe6, 0x90, 0xa0, 0x5a,
        0x05, 0x22, 0x06, 0x58, 0x05, 0x74, 0x10, 0xbb, 0x06, 0x04, 0x8a, 0x26, 0x59, 0x05,
    ];
    rom[p..p + ctrl_nv.len()].copy_from_slice(&ctrl_nv);
    p += ctrl_nv.len();
    rom[p..0x0480].fill(0x90);

    // Patch jump-table dispatch into fetch head at 0x0580 + 18
    let jt = [
        0x81, 0xef, 0xa0, 0x00, 0x03, 0xff, 0x2e, 0xff, 0xa5, 0x00, 0x10,
    ];
    rom[0x0580 + 18..0x0580 + 18 + jt.len()].copy_from_slice(&jt);

    let disc = discover_sdk_link(&rom).unwrap();
    assert_eq!(disc.fetch_variant, FetchVariant::JumpTable);
    assert_eq!(disc.link, expected);
}

#[test]
fn discovers_factored_call_tick_head_and_xor_fetch_variant() {
    let expected = sample_link(MuteTail::SavedPointer, None);
    let mut rom = build_synthetic_sdk_rom(&expected, 0xf000, false, false);

    // Move TICK_HEAD_PAT out of 0x0200 into a helper at 0x0700 and replace
    // the 3 bytes immediately before tick_scan (0x020f - 3 = 0x020c) with
    // `CALL 0x0700` (E8 rel16).
    let tick_head = rom[0x0200..0x020d].to_vec();
    rom[0x0200..0x020f].fill(0x90);
    let helper_off = 0x0700usize;
    rom[helper_off..helper_off + tick_head.len()].copy_from_slice(&tick_head);
    rom[helper_off + tick_head.len()] = 0xc3; // RET
    let call_from = 0x020fusize;
    let rel = (helper_off as isize - call_from as isize) as i16;
    rom[call_from - 3] = 0xe8;
    rom[call_from - 2..call_from].copy_from_slice(&rel.to_le_bytes());

    // Patch FETCH_PAT at 0x0580 to insert `XOR AX, AX` (33 C0) before `INC WORD [SI]`.
    let fetch_xor = [
        0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0x33, 0xc0, 0xff,
        0x04, 0x26, 0x8a, 0x07, 0x43,
    ];
    rom[0x0580..0x0580 + fetch_xor.len()].copy_from_slice(&fetch_xor);

    let disc = discover_sdk_link(&rom).unwrap();
    assert_eq!(disc.tick_offset, (call_from - 3) as u16);
    assert_eq!(disc.link, expected);
}

#[test]
fn preview_discovers_tracks_and_synthesizes_wav() {
    use ws_sound::preview::{clamp_render_seconds, discover_rom_sound, render_rom_track_wav};

    let expected = sample_link(MuteTail::SavedPointer, None);
    let mut rom = build_synthetic_sdk_rom(&expected, 0xf000, false, false);

    // Populate pitch table (12 note periods at pitch_table = 0x0800)
    for class in 0..12u16 {
        let period = 1024u16.saturating_sub(class * 40);
        let at = usize::from(expected.pitch_table) + usize::from(class) * 2;
        rom[at..at + 2].copy_from_slice(&period.to_le_bytes());
    }
    // Populate wave 0 (16 bytes of square-ish wave at wave_bank = 0x0900)
    let wb = usize::from(expected.wave_bank);
    rom[wb..wb + 8].fill(0x00);
    rom[wb + 8..wb + 16].fill(0xff);

    // Populate 2-track BGM at track_table = 0x0b00:
    //   track 0: slot 0 (offset 0), channel 0, sequence at 0x2000
    //   track 1: slot 1 (offset 42), channel 1, sequence at 0x2020
    //   sentinel: invalid slot_offset 0xffff
    let tt = usize::from(expected.track_table);
    rom[tt..tt + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x20]);
    rom[tt + 6..tt + 12].copy_from_slice(&[42, 0x00, 0x01, 0x00, 0x20, 0x20]);
    rom[tt + 12..tt + 18].fill(0xff);

    // Sequence 0 at 0x2000: header [flags=0, wave=0, vol=0x0f, mode=0], note C4 dur 8, end
    rom[0x2000..0x2008].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x40, 0x08, 0xff, 0x00]);
    // Sequence 1 at 0x2020: header [flags=0, wave=0, vol=0x0f, mode=0], note E4 dur 8, end
    rom[0x2020..0x2028].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x44, 0x08, 0xff, 0x00]);

    let report = discover_rom_sound(&rom).expect("discover sound");
    assert_eq!(report.driver, "ws.sound.sdk");
    assert_eq!(report.tracks.len(), 1);
    assert_eq!(report.tracks[0].channels, vec![0, 1]);
    assert_eq!(report.tracks[0].kind, "bgm");
    assert_eq!(report.tracks[0].offset, 0x2000);

    let wav = render_rom_track_wav(&rom, 0, 2.0).expect("render wav");
    assert!(wav.len() > 44);
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");

    // Clamping & OOB track error checks
    assert_eq!(clamp_render_seconds(0.0), 30.0);
    assert_eq!(clamp_render_seconds(-5.0), 30.0);
    assert_eq!(clamp_render_seconds(f32::NAN), 30.0);
    assert_eq!(clamp_render_seconds(0.2), 1.0);
    assert_eq!(clamp_render_seconds(999.0), 180.0);
    assert!(render_rom_track_wav(&rom, 99, 2.0).is_err());
    assert!(discover_rom_sound(&[]).is_err());
    assert!(discover_rom_sound(&[0x55; 256]).is_err());
    assert!(render_rom_track_wav(&[0x55; 256], 0, 2.0).is_err());
}

fn assert_non_silent_unclipped_wav(wav: &[u8]) {
    assert!(wav.len() > 44);
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for chunk in wav[44..].as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*chunk);
        assert!(s != i16::MAX && s != i16::MIN, "WAV sample clipped");
        let f = f64::from(s) / 32768.0;
        sum_sq += f * f;
        count += 1;
    }
    let rms = (sum_sq / count.max(1) as f64).sqrt();
    assert!(rms > 0.01, "expected non-silent WAV, got rms={rms}");
}

#[test]
fn discovers_and_renders_banked_rom1_track_table_variant() {
    use ws_sound::preview::{discover_rom_sound, render_rom_track_wav};

    let mut expected = sample_link(MuteTail::SavedPointer, None);
    expected.extended_opcodes = true;
    expected.slot_stride = 0x30;
    expected.track_table = 0x1000;

    // Build base 64 KiB code segment, then place it in bank 1 of a 128 KiB ROM.
    let mut code = build_synthetic_sdk_rom(&expected, 0x3000, false, false);

    // Patch FETCH_PAT at 0x0580 into FETCH_PAT_C3 (MOV AL,[SI+5]; OUT 0C3h,AL) + jump table.
    let fetch_c3 = [
        0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xb8, 0x00, 0x30, 0x8e, 0xc0, 0x8a, 0x44, 0x05,
        0xe6, 0xc3, 0xff, 0x04, 0x26, 0x8a, 0x07, 0x43, 0x3c, 0xa0, 0x73, 0x03, 0xe9, 0x00, 0x00,
        0x81, 0xef, 0xa0, 0x00, 0x03, 0xff, 0x2e, 0xff, 0xa5, 0x00, 0x10,
    ];
    code[0x0580..0x0580 + fetch_c3.len()].copy_from_slice(&fetch_c3);

    // Replace linear PLAY_PAT at 0x0600 with NOPs and emit banked TrackTable directory loop before fetch (0x0100).
    code[0x0600..0x0620].fill(0x90);
    let mut p = 0x0100usize;
    let play_banked = [
        0x51, // PUSH CX
        0xa3, 0x56, 0x05, // MOV [play_index], AX
        0xbf, 0x00, 0x10, // MOV DI, 0x1000 (dir_offset)
        0xb8, 0x00, 0xf0, // MOV AX, 0xF000 (dir_segment)
        0x8e, 0xc0, // MOV ES, AX
        0x26, 0x83, 0x3d, 0xff, // CMP WORD ES:[DI], -1
        0x74, 0x02, // JE +2
        0x90, 0x90, // loop body placeholder
        0xd1, 0xe0, 0x8b, 0xc8, 0xd1, 0xe0, 0x03, 0xc1, 0x03, 0xd0, // idx * 6; ADD DX, AX
    ];
    code[p..p + play_banked.len()].copy_from_slice(&play_banked);
    p += play_banked.len();
    let _ = p;

    // Bank directory at 0xF000:0x1000 -> bank 0xFE (0xFE % 2 = bank 0), table_offset = 0x0100.
    code[0x1000..0x1006].copy_from_slice(&[0xff, 0xff, 0x00, 0x01, 0xfe, 0x00]);

    // Populate pitch table and square wave 0 in code segment.
    for class in 0..12u16 {
        let period = 1024u16.saturating_sub(class * 40);
        let at = usize::from(expected.pitch_table) + usize::from(class) * 2;
        code[at..at + 2].copy_from_slice(&period.to_le_bytes());
    }
    let wb = usize::from(expected.wave_bank);
    code[wb..wb + 8].fill(0x00);
    code[wb + 8..wb + 16].fill(0xff);

    // Assemble 128 KiB ROM: bank 0 = sequence bank, bank 1 = code segment (0xF000).
    let mut rom = vec![0u8; 0x20000];
    rom[0x10000..0x20000].copy_from_slice(&code);

    // Bank 0 track table at 0x0100: 2-track BGM (slot 0 = 0x00, slot 1 = 0x30).
    rom[0x0100..0x0106].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x02]);
    rom[0x0106..0x010c].copy_from_slice(&[0x30, 0x00, 0x01, 0x00, 0x20, 0x02]);
    rom[0x010c..0x0112].fill(0xff);
    // Sequences at 0x0200 and 0x0220 in bank 0.
    rom[0x0200..0x0208].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x40, 0x10, 0xff, 0x00]);
    rom[0x0220..0x0228].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x44, 0x10, 0xff, 0x00]);

    let disc = discover_sdk_link(&rom).expect("discover banked TrackTable SDK");
    let dir = disc.bank_directory.as_ref().expect("bank directory");
    assert_eq!(dir.mode, BankTableMode::TrackTable);
    assert_eq!(dir.dir_segment, 0xf000);
    assert_eq!(dir.dir_offset, 0x1000);
    assert_eq!(dir.entries.len(), 1);
    assert_eq!(dir.entries[0].bank, 0xfe);

    let report = discover_rom_sound(&rom).expect("discover sound");
    assert_eq!(report.driver, "ws.sound.sdk");
    assert_eq!(report.tracks.len(), 1);
    assert_eq!(report.tracks[0].offset, 0x0200);
    assert_eq!(report.tracks[0].channels, vec![0, 1]);

    let wav = render_rom_track_wav(&rom, 0, 2.0).expect("render banked TrackTable wav");
    assert_non_silent_unclipped_wav(&wav);
}

#[test]
fn discovers_and_renders_banked_rom1_pointer_table_stride34_variant() {
    use ws_sound::preview::{discover_rom_sound, render_rom_track_wav};

    let mut expected = sample_link(MuteTail::SavedPointer, None);
    expected.extended_opcodes = true;
    expected.slot_stride = 0x34;
    expected.track_table = 0x1000;
    expected.globals.play_index = 0;
    expected.globals.voice_active = 0;
    expected.voice_state = 0;
    expected.merge_voice_active = false;
    expected.wave_index_unshifted = true;
    expected.packed_envelope_volumes = true;
    expected.envelope_group_table = Some(0x0d80);

    let mut code = vec![0x90u8; 0x10000];

    // Bank directory loop (PointerTable mode) at 0x0100.
    let play_ptr = [
        0xbf, 0x00, 0x10, // MOV DI, 0x1000
        0xb8, 0x00, 0xf0, // MOV AX, 0xF000
        0x8e, 0xc0, // MOV ES, AX
        0x26, 0x83, 0x3d, 0xff, // CMP WORD ES:[DI], -1
        0x74, 0x02, // JE +2
        0x90, 0x90, // loop body
        0xd1, 0xe2, 0x03, 0xd0, // SHL DX, 1; ADD DX, AX
    ];
    code[0x0100..0x0100 + play_ptr.len()].copy_from_slice(&play_ptr);

    // Separate TICK_HEAD_PAT at 0x0140 (outside 64 bytes of tick_scan).
    let mut p = 0x0140usize;
    let tick_head = [
        0xe4, 0x91, 0x3a, 0x06, 0x5d, 0x05, 0x74, 0x09, 0xa2, 0x5d, 0x05, 0xa8, 0x80,
    ];
    code[p..p + tick_head.len()].copy_from_slice(&tick_head);

    // Factored vibrato helper before tick_scan at 0x0180.
    p = 0x0180;
    let vib = [
        0xbb, 0x30, 0x09, 0x03, 0xd8, 0x8b, 0x54, 0x10, 0x2e, 0x8a, 0x07, 0x98, 0x03, 0xc2, 0xba,
        0x80, 0x00,
    ];
    code[p..p + vib.len()].copy_from_slice(&vib);

    // Tick scan (Form B) at 0x0220.
    p = 0x0220;
    let tick_scan = [
        0xa0, 0x5b, 0x05, 0xa2, 0x55, 0x05, 0x33, 0xc0, 0xa2, 0x50, 0x05, 0xfe, 0x06, 0x54, 0x05,
        0xbe, 0x00, 0x04,
    ];
    code[p..p + tick_scan.len()].copy_from_slice(&tick_scan);
    p += tick_scan.len();

    // CH_PAT_SHL (186 shift form).
    let ch_shl = [
        0x8a, 0x4c, 0x02, 0x80, 0xe1, 0x03, 0x88, 0x0e, 0x52, 0x05, 0xb0, 0x11, 0xd2, 0xe0, 0xa2,
        0x53, 0x05,
    ];
    code[p..p + ch_shl.len()].copy_from_slice(&ch_shl);
    p += ch_shl.len();

    // ENV_IND_PACKED_PAT (indirect envelope group table + nibble-packed 128-byte volume table).
    let env_packed = [
        0x50, 0xbf, 0x80, 0x0d, 0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0x8a, 0x44, 0x15, 0xd0, 0xe0, 0x32,
        0xe4, 0x03, 0xf8, 0x26, 0x8b, 0x3d, 0x83, 0xef, 0x10, 0x58, 0x03, 0xf8, 0x53, 0x8a, 0x64,
        0x08, 0x2e, 0x8a, 0x05, 0x24, 0xf0, 0x0a, 0xc4, 0xbf, 0x30, 0x08, 0x32, 0xe4, 0x8b, 0xd8,
        0xd1, 0xe8, 0x03, 0xf8, 0x2e, 0x8a, 0x05, 0xf6, 0xc3, 0x01,
    ];
    code[p..p + env_packed.len()].copy_from_slice(&env_packed);
    p += env_packed.len();

    // Mute tail (SavedPointer), stride 0x34, CTRL_PAT_NO_VOICE (no voice_active guard).
    let mute = [
        0xe5, 0x84, 0x3d, 0x96, 0x00, 0x72, 0x02, 0x90, 0x90, 0x5e, 0xb8, 0x00,
    ];
    code[p..p + mute.len()].copy_from_slice(&mute);
    p += mute.len();
    let stride = [
        0x83, 0xc6, 0x34, 0xfe, 0x06, 0x55, 0x05, 0x80, 0x3e, 0x55, 0x05, 0x08,
    ];
    code[p..p + stride.len()].copy_from_slice(&stride);
    p += stride.len();
    let ctrl_nv = [
        0xe4, 0x90, 0x8a, 0x26, 0x51, 0x05, 0x80, 0xe4, 0x0f, 0x0a, 0xc4, 0xe6, 0x90, 0xa0, 0x5a,
        0x05, 0x22, 0x06, 0x58, 0x05, 0x74, 0x10, 0xbb, 0x06, 0x04, 0x8a, 0x26, 0x59, 0x05,
    ];
    code[p..p + ctrl_nv.len()].copy_from_slice(&ctrl_nv);

    // Fetch prefix at 0x0480: PITCH_PAT_SHL, WAVE_PAT_SHIFT, SWEEP_PAT.
    p = 0x0480;
    let pitch_shl = [0xd0, 0xe0, 0xbb, 0x00, 0x08, 0x03, 0xd8, 0x2e, 0x8b, 0x1f];
    code[p..p + pitch_shl.len()].copy_from_slice(&pitch_shl);
    p += pitch_shl.len();
    let wave_shift = [
        0xbf, 0x69, 0x05, 0x8a, 0x0e, 0x52, 0x05, 0x32, 0xed, 0x03, 0xf9, 0x8a, 0x44, 0x25, 0x3a,
        0x05, 0x74, 0x20, 0x88, 0x05, 0x32, 0xe4, 0x56, 0xbe, 0x00, 0x0b, 0x32, 0xe4, 0xc1, 0xe0,
        0x04, 0x03, 0xf0, 0xbf, 0x00, 0x01,
    ];
    code[p..p + wave_shift.len()].copy_from_slice(&wave_shift);
    p += wave_shift.len();
    let sweep = [
        0xe6, 0x8d, 0x8a, 0xc4, 0x25, 0x0f, 0x00, 0x48, 0xbe, 0xf1, 0x0a, 0x03, 0xf0, 0x2e, 0x8a,
        0x04, 0xe6, 0x8c,
    ];
    code[p..p + sweep.len()].copy_from_slice(&sweep);

    // FETCH_PAT_C3 + jump table at 0x0580.
    let fetch_c3 = [
        0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xb8, 0x00, 0x30, 0x8e, 0xc0, 0x8a, 0x44, 0x05,
        0xe6, 0xc3, 0xff, 0x04, 0x26, 0x8a, 0x07, 0x43, 0x3c, 0xa0, 0x73, 0x03, 0xe9, 0x00, 0x00,
        0x81, 0xef, 0xa0, 0x00, 0x03, 0xff, 0x2e, 0xff, 0xa5, 0x00, 0x10,
    ];
    code[0x0580..0x0580 + fetch_c3.len()].copy_from_slice(&fetch_c3);

    // Indirect envelope group table at 0x0D80 -> points to 0x0C00; packed envelope volumes at 0x0830.
    code[0x0d80..0x0d82].copy_from_slice(&0x0c00u16.to_le_bytes());
    code[0x0c00..0x0c10].fill(0xf0);
    code[0x0830..0x08b0].fill(0xff);

    // Bank directory at 0xF000:0x1000 -> bank 0xFE (bank 0), ptr table at 0x0000.
    code[0x1000..0x1006].copy_from_slice(&[0xff, 0xff, 0x00, 0x00, 0xfe, 0x00]);

    // Pitch table and wave 1 (at wave_bank + 16, testing unshifted wave index 1).
    for class in 0..12u16 {
        let period = 1024u16.saturating_sub(class * 40);
        let at = usize::from(expected.pitch_table) + usize::from(class) * 2;
        code[at..at + 2].copy_from_slice(&period.to_le_bytes());
    }
    let wb1 = usize::from(expected.wave_bank) + 16;
    code[wb1..wb1 + 8].fill(0x00);
    code[wb1 + 8..wb1 + 16].fill(0xff);

    // Assemble 128 KiB ROM: bank 0 = pointer-table song bank, bank 1 = code segment (0xF000).
    let mut rom = vec![0u8; 0x20000];
    rom[0x10000..0x20000].copy_from_slice(&code);

    // Bank 0 pointer table at 0x0000: song 0 -> 0x0010, sentinel 0x0000.
    rom[0x0000..0x0002].copy_from_slice(&0x0010u16.to_le_bytes());
    rom[0x0002..0x0004].copy_from_slice(&0x0000u16.to_le_bytes());
    // Song 0 track entries at 0x0010 (2 tracks -> 12 bytes, ending at first_seq_off = 0x001C).
    rom[0x0010..0x0016].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x1c, 0x00]);
    rom[0x0016..0x001c].copy_from_slice(&[0x34, 0x00, 0x01, 0x00, 0x2c, 0x00]);
    // Track 0 at 0x001C: header [flags=0, wave=1 (unshifted), vol=0x0f, mode=0], env C1/08, note C4 dur 16, end.
    rom[0x001c..0x0026]
        .copy_from_slice(&[0x00, 0x01, 0x0f, 0x00, 0xc1, 0x08, 0x40, 0x10, 0xff, 0x00]);
    // Track 1 at 0x002C: header [flags=0, wave=1, vol=0x0f, mode=0], note G4 dur 16, end.
    rom[0x002c..0x0034].copy_from_slice(&[0x00, 0x01, 0x0f, 0x00, 0x47, 0x10, 0xff, 0x00]);

    let disc = discover_sdk_link(&rom).expect("discover banked PointerTable stride-0x34 SDK");
    assert_eq!(disc.link, expected);
    let dir = disc.bank_directory.as_ref().expect("bank directory");
    assert_eq!(dir.mode, BankTableMode::PointerTable);
    assert_eq!(dir.entries.len(), 1);

    let report = discover_rom_sound(&rom).expect("discover sound");
    assert_eq!(report.driver, "ws.sound.sdk");
    assert_eq!(report.tracks.len(), 1);
    assert_eq!(report.tracks[0].offset, 0x001c);
    assert_eq!(report.tracks[0].track_count, 2);
    assert_eq!(report.tracks[0].channels, vec![0, 1]);

    let wav = render_rom_track_wav(&rom, 0, 2.0).expect("render banked PointerTable wav");
    assert_non_silent_unclipped_wav(&wav);
}

#[test]
fn discovers_and_renders_banked_low_segment_in_separate_rom_bank() {
    use ws_sound::preview::{discover_rom_sound, render_rom_track_wav};

    let expected = sample_link(MuteTail::SavedPointer, None);
    let mut code_bank = build_synthetic_sdk_rom(&expected, 0x3000, false, false);

    // Populate pitch table & wave 0 in the code bank (CS:).
    for class in 0..12u16 {
        let period = 1024u16.saturating_sub(class * 40);
        let at = usize::from(expected.pitch_table) + usize::from(class) * 2;
        code_bank[at..at + 2].copy_from_slice(&period.to_le_bytes());
    }
    let wb = usize::from(expected.wave_bank);
    code_bank[wb..wb + 8].fill(0x00);
    code_bank[wb + 8..wb + 16].fill(0xff);

    // Place a 4-bank (256 KiB) ROM:
    //   bank 0 (0x00000): unrelated data with one coincidental 6-byte tuple
    //   bank 1 (0x10000): actual banked ES: sequence bank (2-track BGM)
    //   bank 2 (0x20000): caller bank with `MOV AL, 0xFD; OUT 0xC3, AL` (0xFD % 4 == 1)
    //   bank 3 (0x30000): SDK driver code bank (no track table at track_table)
    let mut rom = vec![0x90u8; 0x40000];
    let tt = usize::from(expected.track_table);

    // Bank 0: single coincidental entry (must not win over bank 1).
    rom[tt..tt + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x20]);
    rom[tt + 6..tt + 12].fill(0xff);

    // Bank 1: genuine 2-track BGM at track_table + sequences at 0x2000 / 0x2020.
    let b1 = 0x10000usize;
    rom[b1 + tt..b1 + tt + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x20]);
    rom[b1 + tt + 6..b1 + tt + 12].copy_from_slice(&[42, 0x00, 0x01, 0x00, 0x20, 0x20]);
    rom[b1 + tt + 12..b1 + tt + 18].fill(0xff);
    rom[b1 + 0x2000..b1 + 0x2008]
        .copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x40, 0x08, 0xff, 0x00]);
    rom[b1 + 0x2020..b1 + 0x2028]
        .copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x44, 0x08, 0xff, 0x00]);

    // Bank 2: bank-switch caller (`MOV AL, 0xFD; OUT 0xC3, AL`).
    rom[0x20100..0x20104].copy_from_slice(&[0xb0, 0xfd, 0xe6, 0xc3]);

    // Bank 3: code bank (track_table bytes are 0x90 -> invalid slot_off).
    rom[0x30000..0x40000].copy_from_slice(&code_bank);

    let disc = discover_sdk_link(&rom).expect("discover banked low-segment SDK");
    assert_eq!(disc.segment_file_offset, 0x30000);
    assert_eq!(disc.data_segment, 0x3000);
    assert_eq!(disc.sequence_bank_offset, Some(0x10000));
    assert_eq!(disc.sequence_segment_offset(rom.len()), 0x10000);

    let report = discover_rom_sound(&rom).expect("discover sound report");
    assert_eq!(report.tracks.len(), 1);
    assert_eq!(report.tracks[0].offset, 0x12000);
    assert_eq!(report.tracks[0].channels, vec![0, 1]);

    let wav = render_rom_track_wav(&rom, 0, 2.0).expect("render banked wav");
    assert!(wav.len() > 44);
    assert_eq!(&wav[0..4], b"RIFF");
    let has_non_zero = wav[44..].chunks_exact(2).any(|c| c != [0, 0]);
    assert!(has_non_zero, "banked low-segment WAV should be non-silent");
}

#[test]
fn banked_low_segment_without_valid_bank_returns_no_false_positive() {
    use ws_sound::preview::discover_rom_sound;

    let expected = sample_link(MuteTail::SavedPointer, None);
    let code_bank = build_synthetic_sdk_rom(&expected, 0x3000, false, false);

    // 2-bank ROM where bank 0 is all zeros (coincidental 0x0000 slot_off) and
    // bank 1 has the driver code with no track table.
    let mut rom = vec![0x00u8; 0x20000];
    rom[0x10000..0x20000].copy_from_slice(&code_bank);

    let disc = discover_sdk_link(&rom).expect("discover driver");
    assert_eq!(disc.sequence_bank_offset, None);
    let report = discover_rom_sound(&rom).expect("discover sound");
    assert!(report.tracks.is_empty());
}

#[test]
fn discovers_es_envelope_factored_deferred_call_and_post_fetch_helpers() {
    let expected = sample_link(MuteTail::SavedPointer, None);
    let mut rom = build_synthetic_sdk_rom(&expected, 0x2000, false, false);

    // 1. Switch ENV_PAT segment overrides from CS: (0x2E) to ES: (0x26).
    let env_sig = [
        0x83u8, 0xef, 0x10, 0x03, 0xf8, 0x8a, 0x64, 0x08, 0x2e, 0x8a, 0x05,
    ];
    let env_pos = rom
        .windows(env_sig.len())
        .position(|w| w == env_sig)
        .expect("find ENV_PAT");
    rom[env_pos + 8] = 0x26;
    rom[env_pos + 22] = 0x26;

    // 2. Factor the deferred-apply tail of CTRL_PAT into a near helper at 0x0680.
    let ctrl_head = [0xe4u8, 0x90, 0x8a, 0x26];
    let ctrl_pos = rom
        .windows(ctrl_head.len())
        .position(|w| w == ctrl_head)
        .expect("find CTRL_PAT");
    let tail_start = ctrl_pos + 22;
    let tail = rom[tail_start..tail_start + 16].to_vec();
    rom[tail_start..tail_start + 16].fill(0x90);
    let helper_off = 0x0680usize;
    rom[helper_off..helper_off + tail.len()].copy_from_slice(&tail);
    rom[helper_off + tail.len()] = 0xc3;
    let rel = (helper_off as isize - (tail_start + 3) as isize) as i16;
    rom[tail_start] = 0xe8;
    rom[tail_start + 1..tail_start + 3].copy_from_slice(&rel.to_le_bytes());

    // 3. Move the fetch helper block (0x0480..0x0580) AFTER fetch_off (0x0580) to 0x0700.
    let helpers = rom[0x0480..0x0580].to_vec();
    rom[0x0480..0x0580].fill(0x90);
    rom[0x0700..0x0800].copy_from_slice(&helpers);

    let disc = discover_sdk_link(&rom).expect("discover ES-envelope + factored deferred variant");
    assert_eq!(disc.data_segment, 0x2000);
    assert_eq!(disc.link, expected);
}

#[test]
fn prefers_active_fetch_candidate_when_multiple_driver_copies_exist() {
    use ws_sound::preview::discover_rom_sound;

    let expected = sample_link(MuteTail::SavedPointer, None);
    let dead_copy = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    let mut active_copy = build_synthetic_sdk_rom(&expected, 0xf000, false, false);

    // Populate a valid track table ONLY in the second copy (bank 1 = 0xF000).
    let tt = usize::from(expected.track_table);
    active_copy[tt..tt + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x20]);
    active_copy[tt + 6..tt + 12].copy_from_slice(&[42, 0x00, 0x01, 0x00, 0x20, 0x20]);
    active_copy[tt + 12..tt + 18].fill(0xff);
    active_copy[0x2000..0x2008].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x40, 0x08, 0xff, 0x00]);
    active_copy[0x2020..0x2028].copy_from_slice(&[0x00, 0x00, 0x0f, 0x00, 0x44, 0x08, 0xff, 0x00]);

    // Give the dead copy a different track_table offset (0x0c00) that is empty in bank 1.
    let mut rom = vec![0x90u8; 0x20000];
    rom[0x00000..0x10000].copy_from_slice(&dead_copy);
    rom[0x00105..0x00107].copy_from_slice(&0x0c00u16.to_le_bytes());
    rom[0x10000..0x20000].copy_from_slice(&active_copy);

    let disc = discover_sdk_link(&rom).expect("select active copy");
    assert_eq!(disc.segment_file_offset, 0x10000);
    assert_eq!(disc.link.track_table, expected.track_table);
    let report = discover_rom_sound(&rom).expect("discover tracks from active copy");
    assert_eq!(report.tracks.len(), 1);
}

#[test]
fn discovers_per_slot_es_and_ram_indirect_es_variants() {
    let expected = sample_link(MuteTail::SavedPointer, None);

    // 1. Per-slot ES (`MOV AX, [SI+0x2A]` = 8B 44 2A):
    let mut rom_slot = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    // Insert wave-copy ES load preceding fetch_off (0x0580)
    let wave_seg_load = [
        0xc0, 0xe0, 0x04, 0x03, 0xf8, 0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0xb9, 0x08, 0x00,
    ];
    rom_slot[0x0520..0x0520 + wave_seg_load.len()].copy_from_slice(&wave_seg_load);
    let fetch_slot_es = [
        0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0x8b, 0x44, 0x2a, 0x8e, 0xc0, 0xff, 0x04, 0x26,
        0x8a, 0x07, 0x43,
    ];
    rom_slot[0x0580..0x0580 + fetch_slot_es.len()].copy_from_slice(&fetch_slot_es);

    let disc_slot = discover_sdk_link(&rom_slot).expect("discover per-slot ES SDK");
    assert_eq!(disc_slot.data_segment, 0xf000);
    assert_eq!(disc_slot.link, expected);

    // 2. RAM-indirect ES (`MOV AX, [0x0EF4]` = A1 F4 0E) with two linear banks (0xE000, 0xF000):
    let mut rom_ram = vec![0u8; 0x20000];
    let seg_part = build_synthetic_sdk_rom(&expected, 0xf000, false, false);
    rom_ram[0x10000..0x20000].copy_from_slice(&seg_part);
    rom_ram[0x10520..0x10520 + wave_seg_load.len()].copy_from_slice(&wave_seg_load);
    let fetch_ram_es = [
        0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xa1, 0xf4, 0x0e, 0x8e, 0xc0, 0xff, 0x04, 0x26,
        0x8a, 0x07, 0x43,
    ];
    rom_ram[0x10580..0x10580 + fetch_ram_es.len()].copy_from_slice(&fetch_ram_es);
    // Assign [0x0EF4] = 0xE000 and [0x0EF4] = 0xF000 in ROM code:
    rom_ram[0x12000..0x12006].copy_from_slice(&[0xc7, 0x06, 0xf4, 0x0e, 0x00, 0xe0]);
    rom_ram[0x12010..0x12016].copy_from_slice(&[0xc7, 0x06, 0xf4, 0x0e, 0x00, 0xf0]);

    let disc_ram = discover_sdk_link(&rom_ram).expect("discover RAM-indirect ES SDK");
    assert_eq!(disc_ram.segment_file_offset, 0x10000);
    assert_eq!(disc_ram.all_sequence_segments(), vec![0xe000, 0xf000]);
    assert_eq!(disc_ram.link, expected);
}

#[test]
fn discovers_word_fetch_compact_sdk_variant() {
    let mut rom = vec![0u8; 0x10000];
    // Compact play loop at 0x006f: track_table = 0x0b42
    let mut p = 0x006f;
    let play = [
        0xbf, 0x42, 0x0b, 0xd1, 0xe0, 0x03, 0xf8, 0xd1, 0xe0, 0x03, 0xf8, 0xb8, 0x00, 0xf0, 0x8e,
        0xc0,
    ];
    rom[p..p + play.len()].copy_from_slice(&play);

    // Tick head (masked) at 0x01ae: route_last = 0x0c0a
    p = 0x01ae;
    let head = [
        0xe4, 0x91, 0x3a, 0x06, 0x0a, 0x0c, 0x74, 0x12, 0xa2, 0x0a, 0x0c, 0x24, 0xf6, 0xa8, 0x80,
    ];
    rom[p..p + head.len()].copy_from_slice(&head);

    // Tick scan C at 0x01c8: track_index=0x0c05, first_track=0x0c0b, taken=0x0c00, phase=0x0c04, slots=0x0c1a
    p = 0x01c8;
    let scan = [
        0xc6, 0x06, 0x05, 0x0c, 0x00, 0xa0, 0x0b, 0x0c, 0xa2, 0x00, 0x0c, 0xfe, 0x06, 0x04, 0x0c,
        0xbe, 0x1a, 0x0c,
    ];
    rom[p..p + scan.len()].copy_from_slice(&scan);

    // CH_PAT_SHL at 0x01e0: ch_idx=0x0c02, ch_bits=0x0c03
    p = 0x01e0;
    let ch = [
        0x8a, 0x4c, 0x02, 0x80, 0xe1, 0x03, 0x88, 0x0e, 0x02, 0x0c, 0xb0, 0x11, 0xd2, 0xe0, 0xa2,
        0x03, 0x0c,
    ];
    rom[p..p + ch.len()].copy_from_slice(&ch);

    // VIB_PAT_DISP at 0x021b: vibrato_table=0x0810
    p = 0x021b;
    let vib = [
        0x2e, 0x8a, 0x87, 0x10, 0x08, 0x98, 0x03, 0x44, 0x10, 0xba, 0x80, 0x00,
    ];
    rom[p..p + vib.len()].copy_from_slice(&vib);

    // ENV_PAT_COMPACT at 0x026d: groups=0x0a92, vols=0x0710
    p = 0x026d;
    let env = [
        0xbf, 0x92, 0x0a, 0x83, 0xef, 0x10, 0x03, 0xf8, 0x2e, 0x8a, 0x05, 0x24, 0xf0, 0x0a, 0x44,
        0x08, 0xbf, 0x10, 0x07, 0x03, 0xf8, 0x2e, 0x8a, 0x05, 0x88, 0x44, 0x26,
    ];
    rom[p..p + env.len()].copy_from_slice(&env);

    // Slot stride at 0x0329: stride=0x2a
    p = 0x0329;
    let stride = [
        0x83, 0xc6, 0x2a, 0xfe, 0x06, 0x05, 0x0c, 0x80, 0x3e, 0x05, 0x0c, 0x08,
    ];
    rom[p..p + stride.len()].copy_from_slice(&stride);

    // CTRL_PAT_COMPACT at 0x033a
    p = 0x033a;
    let ctrl = [
        0xe4, 0x90, 0x8a, 0x26, 0x01, 0x0c, 0x0a, 0xc4, 0xe6, 0x90, 0xa0, 0x08, 0x0c, 0x22, 0x06,
        0x06, 0x0c, 0x74, 0x28, 0xbb, 0x20, 0x0c, 0x8a, 0x26, 0x07, 0x0c,
    ];
    rom[p..p + ctrl.len()].copy_from_slice(&ctrl);

    // Voice call sites at 0x0388 (clear=0x0900, start=0x091e)
    p = 0x0388;
    let vcall = [
        0x9a, 0x00, 0x09, 0x00, 0xf0, 0x8a, 0xc8, 0x32, 0xed, 0x8a, 0x44, 0x0c, 0x32, 0xe4, 0x9a,
        0x1e, 0x09, 0x00, 0xf0,
    ];
    rom[p..p + vcall.len()].copy_from_slice(&vcall);

    // PITCH_PAT_DISP at 0x03c4: pitch_table=0x06e0
    p = 0x03c4;
    let pitch = [0x32, 0xe4, 0x8b, 0xd8, 0x2e, 0x8b, 0x9f, 0xe0, 0x06];
    rom[p..p + pitch.len()].copy_from_slice(&pitch);

    // WAVE_PAT_PUSH_ES at 0x03e7: wave_shadow=0x0c16, wave_bank=0x09e2, wave_ram=0x00c0
    p = 0x03e7;
    let wave = [
        0xbf, 0x16, 0x0c, 0x8a, 0x0e, 0x02, 0x0c, 0x32, 0xed, 0x03, 0xf9, 0x8a, 0x44, 0x25, 0x3a,
        0x05, 0x74, 0x2d, 0x88, 0x05, 0x32, 0xe4, 0x06, 0x56, 0xbe, 0xe2, 0x09, 0x03, 0xf0, 0xbf,
        0xc0, 0x00,
    ];
    rom[p..p + wave.len()].copy_from_slice(&wave);

    // SWEEP_PAT_DI at 0x04ab: sweep_table=0x09d3
    p = 0x04ab;
    let sweep = [
        0xe6, 0x8d, 0x8a, 0xc4, 0x25, 0x0f, 0x00, 0x48, 0xbf, 0xd3, 0x09, 0x03, 0xf8, 0x2e, 0x8a,
        0x05, 0xe6, 0x8c,
    ];
    rom[p..p + sweep.len()].copy_from_slice(&sweep);

    // FETCH_PAT_WORD at 0x04dd: data_segment=0xf000
    p = 0x04dd;
    let fetch = [
        0xb8, 0x00, 0xf0, 0x8e, 0xc0, 0x8b, 0x1c, 0xd1, 0xe3, 0x03, 0x5c, 0x03, 0xff, 0x04, 0x26,
        0x8b, 0x07, 0x83, 0xc3, 0x02,
    ];
    rom[p..p + fetch.len()].copy_from_slice(&fetch);

    // clear_voice at 0x0900 (voice_active=0x0c0b, voice_state=0x0c0c)
    rom[0x0900..0x090b].copy_from_slice(&[
        0xc6, 0x06, 0x0b, 0x0c, 0x00, 0xc7, 0x06, 0x0c, 0x0c, 0x00, 0x00,
    ]);
    // start_voice at 0x091e (voice_table=0x6b0a)
    rom[0x091e..0x092c].copy_from_slice(&[
        0xbb, 0x0a, 0x6b, 0xa1, 0x0c, 0x0c, 0xc1, 0xe0, 0x03, 0x03, 0xd8, 0x2e, 0x8b, 0x07,
    ]);

    let disc = discover_sdk_link(&rom).expect("discover word-fetch compact SDK");
    assert_eq!(disc.data_segment, 0xf000);
    assert_eq!(disc.link.slot_stride, 0x2a);
    assert_eq!(disc.link.track_table, 0x0b42);
    assert_eq!(disc.link.pitch_table, 0x06e0);
    assert_eq!(disc.link.wave_bank, 0x09e2);
    assert_eq!(disc.link.sweep_table, 0x09d3);
    assert_eq!(disc.link.voice_state, 0x0c0c);
    assert_eq!(disc.link.voice_table, Some(0x6b0a));
    assert_eq!(disc.link.globals.voice_active, 0x0c0b);
}
