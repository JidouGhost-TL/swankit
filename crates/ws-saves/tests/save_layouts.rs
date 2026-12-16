//! Synthetic records exercise the bundled layouts without retail saves.
use ws_save::checksum::Crc16;
use ws_saves::Format;

fn format(id: &str) -> &'static Format {
    ws_saves::formats()
        .unwrap()
        .iter()
        .find(|f| f.definition()["id"] == id)
        .unwrap()
}

fn valid(f: &Format, b: &[u8]) -> bool {
    f.decode(b, "fixture").unwrap()["valid"] == true
}

fn check_repair(f: &Format, expected: &[u8], offset: usize) {
    assert!(
        valid(f, expected),
        "{:?}",
        f.verify_schema(expected).unwrap().issues
    );
    let mut b = expected.to_vec();
    f.fix(&mut b, "fixture").unwrap();
    assert!(b == expected, "repair changed a good record");
    b[offset] ^= 1;
    assert!(!valid(f, &b));
    f.fix(&mut b, "fixture").unwrap();
    assert!(b == expected, "repair changed unrelated bytes");
}

#[test]
fn battle_and_between_stage_records_have_distinct_crc_extents() {
    let f = format("SD_Gundam_G_Generation_-_Gather_Beat_Japan");
    for (turn, width) in [(2, 0x1000), (0, 0x800)] {
        let mut b = vec![0; 32768];
        for start in (0x5000..0x6000).step_by(width) {
            b[start..start + 2].copy_from_slice(b"GV");
            b[start + 3] = turn;
            b[start + 6] = 13;
            let end = start + width - 2;
            let crc = Crc16::X25.compute(&b[start + 2..end]);
            b[end..end + 2].copy_from_slice(&crc.to_le_bytes());
        }
        check_repair(f, &b, 0x5ffe);
    }
    let mut bad = vec![42; 32768];
    assert!(f.fix(&mut bad, "fixture").is_err());
}
#[test]
fn lane_checksum_starts_after_six_byte_signature() {
    let mut b = [0; 128];
    b[..6].copy_from_slice(b"NAC0YK");
    b[8..10].copy_from_slice(&[253, 1]);
    b[124..].copy_from_slice(&[5, 7, 2, 6]);
    check_repair(format("Engacho_for_WonderSwan_Japan"), &b, 126);
}
#[test]
fn only_marked_stage_maps_participate() {
    let mut b = [0; 2048];
    b[0x400] = 3;
    b[0x5fe..0x600].copy_from_slice(&0x974cu16.to_le_bytes());
    let f = format("Lode_Runner_for_WonderSwan_Japan");
    f.fix(&mut b, "fixture").unwrap();
    assert_eq!(&b[0x3fa..0x3fe], &[0; 4]);
    check_repair(f, &b, 0x5fa);
}
#[test]
fn unused_slots_do_not_require_checksums() {
    let mut b = [0; 32768];
    b[16..32].copy_from_slice(b"ROMASAGA-R-1.0.0");
    b[0x24] = 1;
    b[0x40] = 2;
    b[0x22] = 2;
    b[0x40 + 0xeac] = 7;
    check_repair(format("Romancing_Sa-Ga_Japan"), &b, 0x22);
}
#[test]
fn full_image_has_two_xor_copies_and_no_standalone_block() {
    let mut b = [0; 32768];
    b[0x6000] = 1;
    b[0x60ce] = 1;
    b[0x6460] = 4;
    b[0x6c60] = 4;
    check_repair(
        format("Neon_Genesis_Evangelion_-_Shito_Ikusei_Japan"),
        &b,
        0x6460,
    );
}
#[test]
fn indexed_word_sums_feed_the_total() {
    let mut b = [0; 32768];
    b[16..32].copy_from_slice(b"- Shaman King !-");
    b[0x4e4] = 24;
    b[0x4e6] = 24;
    for (start, end) in [(0x20, 0x9ba), (0x9bc, 0x1356), (0x20, 0x1358)] {
        let sum = b[start..end]
            .chunks_exact(2)
            .enumerate()
            .fold(0u16, |s, (i, w)| {
                s.wrapping_add(i as u16)
                    .wrapping_add(u16::from_le_bytes([w[0], w[1]]))
            });
        b[end..end + 2].copy_from_slice(&sum.to_le_bytes());
    }
    check_repair(format("Shaman_King_-_Asu_e_no_Ishi_Japan_Rev_1"), &b, 0x9ba);
}
#[test]
fn unsealed_settings_do_not_activate_backup_restore() {
    let f = format("MobileWonderGate_Japan_Rev_1");
    let mut b = vec![0; 524288];
    b[61080..61102].copy_from_slice(b"WonderGate 1.0.1_04302");
    b[0x60010] = 1;
    assert!(valid(f, &b));
    let before = b.clone();
    f.fix(&mut b, "fixture").unwrap();
    assert!(b == before);
    b[0x6fff0] = 1;
    assert!(!valid(f, &b));
}
#[test]
fn loadable_header_does_not_hide_bad_pages() {
    let f = format("Terrors_Japan");
    let mut b = [0; 32768];
    b[..2].copy_from_slice(&0x114u16.to_le_bytes());
    b[6..8].copy_from_slice(&0x114u16.to_le_bytes());
    b[22] = 1;
    let v = f.decode(&b, "fixture").unwrap();
    assert_eq!(v["checksum_ok"], false);
    assert_eq!(v["valid"], true);
    b[6] ^= 1;
    assert!(!valid(f, &b));
}

#[test]
fn masked_flags_and_sparse_character_and_point_words() {
    let f = format("Inuyasha_-_Fuuun_Emaki_Japan");
    for flag in [0x10u8, 0x20, 0x30] {
        let mut b = vec![0; 32768];
        b[0x5000] = flag | 3;
        b[0x5001] = 255;
        b[0x5002] = 1;
        b[0x5036] = 2;
        b[0x5104] = 3;
        b[0x51b3] = 4;
        b[0x5280] = 5;
        b[0x545f] = 6;
        for i in [0x5038, 0x5106, 0x5288, 0x545c] {
            b[i] = 99;
        }
        let sum = 0x17efu16 + u16::from(flag) + 0x0a0b;
        b[0x503a..0x503c].copy_from_slice(&sum.to_le_bytes());
        check_repair(f, &b, 0x503a);
    }
}

#[test]
fn story_and_collection_headers_pair_sum_with_xor() {
    let f = format("Memories_Off_-_Festa_Japan");
    let mut b = vec![0; 32768];
    for (h, len) in [(0x20, 5), (0x80, 5), (0x100, 68), (0x200, 68)] {
        b[h..h + 3].copy_from_slice(&[2, 252, 255]);
        b[h + 1 + len] = 3;
    }
    for h in [0x20, 0x80, 0x100, 0x200] {
        check_repair(f, &b, h + 1);
    }
}

#[test]
fn copy_sums_exclude_three_delimiters() {
    let f = format("SD_Gundam_Eiyuu_Den_-_Kishi_Densetsu_Japan");
    let mut b = vec![0; 32768];
    for base in [0xcf8, 0x1779] {
        b[base] = b'B';
        b[base + 0x425] = b'E';
        b[base + 0xa7e] = b'C';
        for i in [1, 0x424, 0x426, 0xa7d] {
            b[base + i] = 128;
        }
        b[base + 0xa80] = 2;
        check_repair(f, &b, base + 0xa7f);
    }
    b[0xcf8] = 0;
    assert!(f.fix(&mut b, "fixture").is_err());
}

#[test]
fn active_slot_and_record_sums_precede_global_words() {
    let f = format("Super_Robot_Taisen_Compact_for_WonderSwan_Color_Japan");
    let mut b = vec![0; 32768];
    b[0] = 55;
    b[0x33e7] = 123;
    b[0x742a] = 123;
    for (start, mark, len) in [
        (0x33eb, 0x53c0, 0x1fd0),
        (0x53c4, 0x63a5, 0xfe0),
        (0x63a9, 0x738a, 0xfe0),
        (0x738e, 0x73b1, 34),
        (0x73b5, 0x73d8, 34),
        (0x73dc, 0x73ff, 34),
        (0x7403, 0x7426, 34),
    ] {
        b[mark] = 123;
        b[start] = 11;
        b[start + len - 1] = 9;
        b[start + len] = 31;
        b[mark + 2..mark + 4].copy_from_slice(&[11, 9]);
    }
    let sum = b[0x33eb..0x741b].chunks_exact(2).fold(0u16, |s, w| {
        s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
    });
    for offset in [0x33e9, 0x742c] {
        b[offset..offset + 2].copy_from_slice(&sum.to_le_bytes());
    }
    for offset in [
        0x53c2, 0x63a7, 0x738c, 0x73b3, 0x73da, 0x7401, 0x7428, 0x33e9, 0x742c,
    ] {
        check_repair(f, &b, offset);
    }
}

#[test]
fn word_sum_covers_the_record_after_the_checksum() {
    let f = format("Wonder_Stadium_Japan");
    let mut b = vec![0; 32768];
    b[..15].copy_from_slice(b"WONDER STADIUM ");
    b[0x16e..0x170].copy_from_slice(&0xfffeu16.to_le_bytes());
    b[0x1a4..0x1a6].copy_from_slice(&0x8156u16.to_le_bytes());
    b[0x16c..0x16e].copy_from_slice(&0x8154u16.to_le_bytes());
    check_repair(f, &b, 0x16c);
    for offset in [0x16e, 0x1a5] {
        b[offset] ^= 1;
        assert!(!valid(f, &b));
        b[offset] ^= 1;
    }
    b[0x16b] ^= 1;
    b[0x1a6] ^= 1;
    assert!(valid(f, &b));
}

#[test]
fn roster_and_seeded_score_fold_the_final_byte_into_the_low_lane() {
    let f = format("Wonder_Stadium_99_Japan");
    let mut b = vec![0; 32768];
    b[..16].copy_from_slice(b"WONSTA 99 VER001");
    b[18] = 0xfe;
    b[343] = 3;
    b[16..18].copy_from_slice(&0x0301u16.to_le_bytes());
    b[366] = 0xff;
    b[420] = 2;
    b[364..366].copy_from_slice(&0x1001u16.to_le_bytes());
    check_repair(f, &b, 16);
    check_repair(f, &b, 365);
    for offset in [18, 343, 366, 419, 420] {
        b[offset] ^= 1;
        assert!(!valid(f, &b));
        b[offset] ^= 1;
    }
    b[344] ^= 1;
    b[421] ^= 1;
    assert!(valid(f, &b));
}

#[test]
fn compact_part_two_repairs_shorter_slots_and_both_area_checksums() {
    let f = format("Super_Robot_Taisen_Compact_2_-_Dai-2-bu_-_Uchuu_Gekishin_Hen_Japan_Rev_4");
    let mut b = vec![0; 32768];
    b[0x33e7] = 123;
    b[0x7424] = 123;
    for (base, marker, len) in [
        (0x33eb, 0x53be, 0x1fd0),
        (0x53c2, 0x63a1, 0xfd0),
        (0x63a5, 0x7384, 0xfd0),
        (0x7388, 0x73ab, 34),
        (0x73af, 0x73d2, 34),
        (0x73d6, 0x73f9, 34),
        (0x73fd, 0x7420, 34),
    ] {
        b[base] = 17;
        b[base + len - 1] = 3;
        b[base + len] = 1;
        b[marker] = 123;
        b[marker + 2..marker + 4].copy_from_slice(&[17, 3]);
    }
    let area = b[0x33eb..0x741b].chunks_exact(2).fold(0u16, |sum, pair| {
        sum.wrapping_add(u16::from_le_bytes([pair[0], pair[1]]))
    });
    for offset in [0x33e9, 0x7426] {
        b[offset..offset + 2].copy_from_slice(&area.to_le_bytes());
    }
    for offset in [
        0x53c0, 0x63a3, 0x7386, 0x73ad, 0x73d4, 0x73fb, 0x7422, 0x33e9, 0x7426,
    ] {
        check_repair(f, &b, offset);
    }
    b[0x7424] = 0;
    assert!(!valid(f, &b));
}

#[test]
fn compact_part_two_recognizes_empty_markers_but_not_unknown_values() {
    let f = format("Super_Robot_Taisen_Compact_2_-_Dai-2-bu_-_Uchuu_Gekishin_Hen_Japan_Rev_4");
    let mut b = vec![0; 32768];
    b[0x33e7] = 123;
    b[0x7424] = 123;
    for offset in [0x53be, 0x63a1, 0x7384, 0x73ab, 0x73d2, 0x73f9, 0x7420] {
        b[offset..offset + 4].fill(0xff);
    }
    for marker in [0xffffu16, 0x1111] {
        b[0x63a1..0x63a3].copy_from_slice(&marker.to_le_bytes());
        let area = b[0x33eb..0x741b].chunks_exact(2).fold(0u16, |sum, pair| {
            sum.wrapping_add(u16::from_le_bytes([pair[0], pair[1]]))
        });
        for offset in [0x33e9, 0x7426] {
            b[offset..offset + 2].copy_from_slice(&area.to_le_bytes());
        }
        assert_eq!(valid(f, &b), marker == 0xffff);
    }
}

#[test]
fn anode_crc_includes_end_marker_and_preserves_padding() {
    let f = format("Digimon_Adventure_-_Anode_Tamer_Japan_Rev_1");
    let mut b = vec![0; 32768];
    for base in [0x6000, 0x6b29] {
        b[base..base + 3].copy_from_slice(&[2, 0x1f, 0x0b]);
        b[base + 0xb0c] = 30;
        let end = base + 0xb23;
        b[end - 1] = 3;
        let crc = Crc16::KERMIT.compute(&b[base + 1..end]);
        b[end..end + 2].copy_from_slice(&crc.to_le_bytes());
        b[end + 2] = 0xab;
    }
    check_repair(f, &b, 0x6b23);
    check_repair(f, &b, 0x764d);
}

#[test]
fn last_stand_adds_constant_to_each_word_sum() {
    let mut b = vec![0; 32768];
    for base in (0x2000..0x6000).step_by(4096) {
        b[base..base + 2].copy_from_slice(&1200u16.to_le_bytes());
        b[base + 0xffd] = 0xff;
        let sum = (0x579du16 + 1200).wrapping_add(0xff00);
        b[base + 0xffe..base + 4096].copy_from_slice(&sum.to_le_bytes());
    }
    check_repair(format("Last_Stand_Japan"), &b, 0x5fff);
}

#[test]
fn chocobo_repairs_both_copies_without_writing_live_memory() {
    let f = format("Hataraku_Chocobo_Japan");
    let mut b = vec![0; 32768];
    b[0x3ff] = 0xa5;
    for base in [0x7700, 0x7b00] {
        b[base] = 0xff;
        b[base + 1022] = 0x4b;
        b[base + 1023] = 0x4a;
    }
    check_repair(f, &b, 0x7aff);
    check_repair(f, &b, 0x7eff);
}

#[test]
fn graduation_leaves_unused_slots_zeroed() {
    let mut b = vec![0; 32768];
    for base in [0, 0x573] {
        b[base + 2..base + 12].copy_from_slice(b"Graduation");
        b[base + 0x56e] = 0x87;
        b[base + 0x318] = 1;
        b[base + 0x319] = 1;
        b[base + 0x31f] = 1;
        let sum = 1 + 3 + 0x87 + b"Graduation".iter().map(|&v| u16::from(v)).sum::<u16>();
        b[base..base + 2].copy_from_slice(&sum.to_le_bytes());
    }
    check_repair(format("Sotsugyou_for_WonderSwan_Japan_Rev_1"), &b, 0x573);
}

#[test]
fn keiba_pairs_low_funds_words_and_race_class_without_copying_working_data() {
    let f = format("Kyousouba_Ikusei_Simulation_-_Keiba_Japan_Rev_1");
    let mut image = vec![0; 32768];
    image[0..2].copy_from_slice(&0xace6u16.to_le_bytes());
    for base in [702, 16384] {
        image[base + 2..base + 4].copy_from_slice(&0xb2e6u16.to_le_bytes());
        image[base + 33..base + 35].copy_from_slice(&320u16.to_le_bytes());
        image[base + 48] = 1;
    }
    image[800] = 7;
    f.fix(&mut image, "fixture").unwrap();
    assert!(valid(f, &image));
    let original = image.clone();
    for (field, other, value) in [
        (8, 72, serde_json::json!([65, 1])),
        (18, 73, serde_json::json!(0)),
    ] {
        let group = f.copy_group_for_field(field).expect("mirrored field");
        assert_eq!(group.fields, [field, other]);
        for index in &group.fields {
            f.set_field(&mut image, *index, &value).unwrap();
        }
    }
    f.fix(&mut image, "fixture").unwrap();
    assert!(valid(f, &image));
    let mut expected = original;
    for base in [702, 16384] {
        expected[base + 33] = 65;
        expected[base + 48] = 0;
        let sum = expected[base + 2..base + 7150]
            .chunks_exact(2)
            .fold(0u16, |n, w| {
                n.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
            });
        expected[base..base + 2].copy_from_slice(&sum.to_le_bytes());
    }
    assert!(image == expected);
}

#[test]
fn numbered_slots_require_both_markers_in_one_record() {
    let f = format("Hunter_X_Hunter_-_Sorezore_no_Ketsui_Japan");
    let mut b = [0; 2048];
    b[12..15].copy_from_slice(&[1, 128, 15]);
    assert!(!valid(f, &b));
    b.fill(0);
    b[0] = 1;
    b[806..808].copy_from_slice(&[0x55, 0xaa]);
    assert!(!valid(f, &b));
    b[606] = 4;
    assert!(valid(f, &b));
    b[606] = 3;
    assert!(!valid(f, &b));
}

#[test]
fn puzzle_loader_checks_magic_and_signed_word_limits() {
    let f = format("Kurupara_Japan_Rev_1");
    let mut b = [0; 2048];
    b[100] = 1;
    assert!(!valid(f, &b));
    b[..2].copy_from_slice(&[0x11, 0x19]);
    for (i, limit) in [(7, 80), (0x12, 18), (0x1f, 18)] {
        b[2 * i] = limit;
        assert!(valid(f, &b));
        b[2 * i] += 1;
        assert!(!valid(f, &b));
        b[2 * i..2 * i + 2].fill(0xff);
        assert!(valid(f, &b));
    }
}

#[test]
fn either_signed_card_record_is_loadable_but_checks_stay_strict() {
    let f = format("Hanafuda_Shiyouyo_Japan");
    for (start, size, check) in [(0x4150, 0x139, 0x43ea), (0x4289, 0x160, 0x43eb)] {
        let mut b = [0u8; 32768];
        let sum = |data: &[u8]| {
            data.iter()
                .enumerate()
                .fold(0u8, |acc, (i, v)| acc.wrapping_add(*v ^ i as u8))
        };
        b[0x4254] = 1; // The mapped year must be positive, even when the other slot is loaded.
        b[start..start + 13].copy_from_slice(b"ALREADYSAVED\0");
        b[check] = sum(&b[start..start + size]);
        let v = f.decode(&b, "fixture").unwrap();
        assert_eq!(
            v["valid"], true,
            "start={start} issues={} checks={}",
            v["issues"], v["checks"]
        );
        assert_eq!(v["checksum_ok"], false);
        b[check] ^= 1;
        assert!(!valid(f, &b));
        b[start + 12] = 1;
        b[check] = sum(&b[start..start + size]);
        assert!(!valid(f, &b));
    }
}

#[test]
fn graduation_requires_a_signed_slot_independent_of_the_live_copy() {
    let f = format("Sotsugyou_for_WonderSwan_Japan_Rev_1");
    let mut b = [0u8; 32768];
    let signature = b"Graduation";
    for field in [0x318, 0x319, 0x31f] {
        b[field] = 1;
    }
    let sum = 4 + signature.iter().map(|&v| u16::from(v)).sum::<u16>();
    b[2..12].copy_from_slice(signature);
    b[..2].copy_from_slice(&sum.to_le_bytes());
    assert!(!valid(f, &b));
    b[0] ^= 1;
    for i in 0..4 {
        let mut image = b;
        let start = 0x573 + i * 0x800;
        for field in [0x318, 0x319, 0x31f] {
            image[start + field] = 1;
        }
        image[start + 2..start + 12].copy_from_slice(signature);
        image[start..start + 2].copy_from_slice(&sum.to_le_bytes());
        let v = f.decode(&image, "fixture").unwrap();
        assert_eq!(
            v["valid"], true,
            "start={start} issues={} checks={}",
            v["issues"], v["checks"]
        );
        assert_eq!(v["checksum_ok"], false);
        let mut invalid_day = image;
        invalid_day[start + 0x318] = 0;
        invalid_day[start..start + 2].copy_from_slice(&(sum - 1).to_le_bytes());
        assert!(!valid(f, &invalid_day));
        image[start] ^= 1;
        assert!(!valid(f, &image));
        image[start + 2..start + 4].swap(0, 1);
        image[start] ^= 1;
        assert!(!valid(f, &image));
    }
}

#[test]
fn blue_wing_repair_restores_only_a_marker_identified_by_the_save_kind() {
    let format = format("Blue_Wing_Blitz_Japan");
    for (kind, start, marker, inactive_marker) in
        [(1u8, 0x7600, 0x7a00, 0x6c00), (2, 0x6000, 0x6c00, 0x7a00)]
    {
        let mut bytes = [0u8; 32768];
        bytes[0x5ff0] = kind;
        bytes[start] = 17;
        bytes[marker] = 0x49;
        bytes[marker + 1] = 17 + 0x49;
        assert!(valid(format, &bytes));
        let original = bytes;
        bytes[marker] ^= 1;
        assert!(!valid(format, &bytes));
        format.fix(&mut bytes, "fixture").unwrap();
        assert_eq!(bytes, original);
        assert_eq!(bytes[inactive_marker], 0);
    }
    let mut bytes = [0u8; 32768];
    bytes[0x5ff0] = 3;
    let original = bytes;
    assert!(format.fix(&mut bytes, "fixture").is_err());
    assert_eq!(bytes, original);
}

#[test]
fn marker_only_repair_requires_a_single_bit_difference() {
    let format = format("Armored_Unit_Japan");
    let mut bytes = [0u8; 32768];
    bytes[0x1e00..0x1e04].copy_from_slice(b"MS\x01\x03");
    bytes[0x1e20] = 17;
    let original = bytes;
    bytes[0x1e01] ^= 2;
    format.fix(&mut bytes, "fixture").unwrap();
    assert_eq!(bytes, original);

    bytes[0x1e01] ^= 3;
    let damaged = bytes;
    assert!(format.fix(&mut bytes, "fixture").is_err());
    assert_eq!(bytes, damaged);
}

#[test]
fn story_marker_repair_requires_the_original_checksum() {
    let format = format("Uzumaki_-_Denshi_Kaiki_Hen_Japan_Rev_4");
    let mut bytes = [0u8; 128];
    bytes[2..4].copy_from_slice(b"UZ");
    bytes[22..24].copy_from_slice(&u16::from_le_bytes(*b"UZ").to_le_bytes());
    let original = bytes;
    bytes[2] ^= 1;
    format.fix(&mut bytes, "fixture").unwrap();
    assert_eq!(bytes, original);

    bytes[2] ^= 1;
    bytes[22] ^= 1;
    let damaged = bytes;
    assert!(format.fix(&mut bytes, "fixture").is_err());
    assert_eq!(bytes, damaged);
}

#[test]
fn keiba_requires_boot_header_and_a_matching_copy() {
    let f = format("Kyousouba_Ikusei_Simulation_-_Keiba_Japan_Rev_1");
    let mut image = vec![0; 32768];
    image[..2].copy_from_slice(&0xace6u16.to_le_bytes());
    for base in [702, 16384] {
        image[base..base + 2].copy_from_slice(&0xb2e6u16.to_le_bytes());
        image[base + 2..base + 4].copy_from_slice(&0xb2e6u16.to_le_bytes());
    }
    assert!(valid(f, &image));
    image[702] ^= 1;
    let decoded = f.decode(&image, "fixture").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["checksum_ok"], false);
    image[0] ^= 1;
    assert!(!valid(f, &image));
    image[0] ^= 1;
    image[16384] ^= 1;
    assert!(!valid(f, &image));
    image[16384..16388].fill(0);
    assert!(!valid(f, &image));
    image[702] ^= 1;
    assert!(valid(f, &image));
}

#[test]
fn doraemon_can_resume_from_either_marked_copy() {
    let f = format("Pocket_no_Naka_no_Doraemon_Japan");
    let mut image = vec![0; 2048];
    for base in [0, 1024] {
        image[base..base + 4].copy_from_slice(&[1, 2, 3, 4]);
        image[base + 4..base + 6].copy_from_slice(&0x0604u16.to_le_bytes());
    }
    assert!(valid(f, &image));
    for base in [0, 1024] {
        image[base + 4] ^= 1;
        let decoded = f.decode(&image, "fixture").unwrap();
        assert_eq!(decoded["valid"], true);
        assert_eq!(decoded["checksum_ok"], false);
        image[1024 - base] ^= 1;
        assert!(!valid(f, &image));
        image[1024 - base] ^= 1;
        image[base + 4] ^= 1;
    }
    image[4] ^= 1;
    image[1028] ^= 1;
    assert!(!valid(f, &image));
}

#[test]
fn formatted_media_can_have_no_story_or_no_occupied_slot() {
    let f = format("Uzumaki_-_Denshi_Kaiki_Hen_Japan_Rev_4");
    let mut image = [0; 128];
    image[..2].copy_from_slice(&0xf32du16.to_le_bytes());
    assert!(valid(f, &image));
    image[4] = 1;
    image[22] = 1;
    assert!(!valid(f, &image));
    let f = format("Romancing_Sa-Ga_Japan");
    let mut image = vec![0; 32768];
    image[16..32].copy_from_slice(b"ROMASAGA-R-1.0.0");
    image[64..3820].fill(0xcc);
    assert!(valid(f, &image));
    image[36] = 1;
    let sum = image[64..3820]
        .iter()
        .fold(0u16, |acc, byte| acc.wrapping_add(u16::from(*byte)));
    image[34..36].copy_from_slice(&sum.to_le_bytes());
    assert!(!valid(f, &image));
}

#[test]
fn empty_diaries_preserve_options_but_do_not_hide_damaged_records() {
    let f = format("Cardcaptor_Sakura_-_Sakura_to_Fushigi_na_Clow_Card_Japan");
    let mut b = vec![0; 32768];
    b[29008..29011].copy_from_slice(&[2, 20, 0]);
    b[29031] = 3;
    let crc = Crc16::KERMIT.compute(&b[29009..29032]);
    b[29032..29034].copy_from_slice(&crc.to_le_bytes());
    assert!(valid(f, &b));
    b[29032] ^= 1;
    assert!(!valid(f, &b));
    b[29032] ^= 1;
    b[28672] = 2;
    assert!(!valid(f, &b));
    b[28673] = 102;
    b[28777] = 3;
    for month in [0, 1, 13] {
        b[28770] = month;
        let crc = Crc16::KERMIT.compute(&b[28673..28778]);
        b[28778..28780].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(valid(f, &b), month == 1);
    }
}

#[test]
fn pilot_ability_is_required_only_after_registration() {
    let f = format("Mobile_Suit_Gundam_MSVS_Japan");
    let mut b = vec![0; 32768];
    b[28672..28675].copy_from_slice(&[2, 244, 2]);
    b[29431] = 3;
    for (registered, ability, expected) in [(0, 0, true), (1, 0, false), (1, 50, true)] {
        b[29070] = registered;
        b[29118] = ability;
        let crc = Crc16::KERMIT.compute(&b[28673..29432]);
        b[29432..29434].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(valid(f, &b), expected);
    }
}

#[test]
fn large_sram_images_need_their_format_marker() {
    for (name, size, offset) in [
        ("Taikyoku_Igo_-_Heisei_Kiin_Japan", 131072, 484),
        ("Tenori-on_Japan_En", 262144, 262124),
    ] {
        let f = format(name);
        let mut b = vec![0; size];
        b[0] = 1;
        assert!(!valid(f, &b));
        let marker: Vec<u8> = serde_json::from_value(
            f.definition()["schema_rules"]["outer_guards"][0]["bytes"].clone(),
        )
        .unwrap();
        b[offset..offset + marker.len()].copy_from_slice(&marker);
        assert!(valid(f, &b));
        b[offset] ^= 1;
        assert!(!valid(f, &b));
    }
}
