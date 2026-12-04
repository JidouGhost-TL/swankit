use serde_json::json;
use ws_saves::{format, DecodeContext};

#[test]
fn buffers_evolution_decodes_records_and_rejects_blank() {
    let f = format("Buffers_Evolution_Japan").unwrap();
    let blank = [0u8; 2048];
    assert_eq!(f.decode(&blank, "blank.eep").unwrap()["valid"], false);
    assert!(f
        .recognize_with_context(&blank, "blank.eep", &DecodeContext::default())
        .unwrap()
        .is_none());

    let mut img = [0u8; 2048];
    f.set_field(&mut img, 0, &json!(0x0003)).unwrap(); // course_clear_mask_lo
    f.set_field(&mut img, 2, &json!(0x01)).unwrap(); // progress_flags
    f.set_field(&mut img, 4, &json!(1)).unwrap(); // second_course_set_unlocked
    let decoded = f.decode(&img, "save.eep").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["course_clear_mask"], 3);
    assert_eq!(decoded["progress_flags"], 1);
    assert_eq!(decoded["second_course_set_unlocked"], 1);
    assert!(f
        .recognize_with_context(&img, "save.eep", &DecodeContext::default())
        .unwrap()
        .is_some());
}

#[test]
fn digimon_medley_checksum_verify_edit_and_repair_roundtrip() {
    let f = format("Digimon_Tamers_-_Digimon_Medley_Japan_Rev_1").unwrap();
    let mut img = [0u8; 2048];
    img[0] = b'D';
    img[1] = b'1';
    img[2] = 5;
    img[3] = 0;
    img[8] = 0x34;
    img[9] = 0x12;
    // Before repair, checksum fails
    let before = f.decode(&img, "medley.eep").unwrap();
    assert_eq!(before["signature_valid"], true);
    assert_eq!(before["checksum_ok"], false);
    assert_eq!(before["valid"], false);

    // Repair recomputes 8-bit XOR at 0x7E and 8-bit SUM at 0x7F
    f.fix(&mut img, "medley.eep").unwrap();
    let after = f.decode(&img, "medley.eep").unwrap();
    assert_eq!(after["checksum_ok"], true);
    assert_eq!(after["valid"], true);
    assert_eq!(after["progress_words_a"][0], 0x1234);
    assert!(f
        .recognize_with_context(&img, "medley.eep", &DecodeContext::default())
        .unwrap()
        .is_some());

    // Edit state_byte_1c91 (field 6) and repair
    f.set_field(&mut img, 6, &json!(0x5a)).unwrap();
    assert_eq!(f.decode(&img, "medley.eep").unwrap()["checksum_ok"], false);
    f.fix(&mut img, "medley.eep").unwrap();
    let edited = f.decode(&img, "medley.eep").unwrap();
    assert_eq!(edited["checksum_ok"], true);
    assert_eq!(edited["valid"], true);
    assert_eq!(edited["state_byte_1c91"], 0x5a);
}

#[test]
fn saiyuuki_retribution_magic_and_mirror_detection() {
    let f =
        format("Gensou_Maden_Saiyuuki_Retribution_-_Hi_no_Ataru_Basho_de_Japan_Rev_2").unwrap();
    let blank = [0u8; 2048];
    assert_eq!(f.decode(&blank, "blank.eep").unwrap()["valid"], false);

    let mut img = [0u8; 2048];
    // Boot format magic 0x0710 at words 0x12 and 0x18
    img[0x24] = 0x10;
    img[0x25] = 0x07;
    img[0x30] = 0x10;
    img[0x31] = 0x07;
    let boot = f.decode(&img, "boot.eep").unwrap();
    assert_eq!(boot["format_magic_primary"], true);
    assert_eq!(boot["format_magic_secondary"], true);
    assert_eq!(boot["has_save"], false);
    assert_eq!(boot["valid"], true);

    // Committed save markers 0x1234 / 0x5678 and mirrored clear count
    img[0x20] = 0x34;
    img[0x21] = 0x12;
    img[0x30] = 0x78;
    img[0x31] = 0x56;
    f.set_field(&mut img, 2, &json!(3)).unwrap();
    f.set_field(&mut img, 4, &json!(3)).unwrap();
    let saved = f.decode(&img, "save.eep").unwrap();
    assert_eq!(saved["has_save"], true);
    assert_eq!(saved["clear_count_primary"], 3);
    assert_eq!(saved["clear_count_backup"], 3);
    assert_eq!(saved["mirror_match"], true);
    assert_eq!(saved["valid"], true);
}

#[test]
fn gunpey_and_tare_panda_validate_magic_digits_and_unlocks() {
    let gp = format("GunPey_Japan").unwrap();
    let mut gimg = [0u8; 2048];
    assert_eq!(gp.decode(&gimg, "blank.eep").unwrap()["valid"], false);
    gimg[0] = 0x01;
    gimg[1] = 0x51;
    gimg[2..8].copy_from_slice(&[0, 1, 2, 3, 4, 5]);
    let gd = gp.decode(&gimg, "gp.eep").unwrap();
    assert_eq!(gd["valid"], true);
    assert_eq!(gd["mode0_best_score"], 12345);
    // Out-of-range digit (> 9) must fail boot validation
    gimg[2] = 10;
    assert_eq!(gp.decode(&gimg, "bad.eep").unwrap()["valid"], false);

    let tp = format("Tare_Panda_no_GunPey_Japan").unwrap();
    let mut timg = [0u8; 2048];
    timg[0] = 0x01;
    timg[1] = 0x51;
    timg[0x30] = 0x03; // extra_mode_unlock from A+Y1+Y4 boot combo
    timg[0x32] = 0x01; // history_index
    timg[0xd4] = 0x02; // history_flags[0]
    let td = tp.decode(&timg, "tare.eep").unwrap();
    assert_eq!(td["valid"], true);
    assert_eq!(td["extra_mode_unlock"], 3);
    assert_eq!(td["history_index"], 1);
    assert_eq!(td["history"][0]["flag"], 2);
    // GunPey must not hijack a Tare_Panda save image.
    assert_eq!(gp.decode(&timg, "tare.eep").unwrap()["valid"], false);
    assert!(gp
        .recognize_with_context(&timg, "tare.eep", &DecodeContext::default())
        .unwrap()
        .is_none());
}

#[test]
fn nice_on_slot_commit_flag_recognition() {
    let f = format("Nice_On_Japan_Rev_1").unwrap();
    let mut img = [0u8; 2048];
    assert!(f
        .recognize_with_context(&img, "blank.eep", &DecodeContext::default())
        .unwrap()
        .is_none());

    img[0] = 1; // slot 1 committed
    img[1] = 4;
    img[2] = 7;
    let decoded = f.decode(&img, "niceon.eep").unwrap();
    assert_eq!(decoded["committed_slots"], 1);
    assert_eq!(decoded["slots"][0]["valid"], true);
    assert_eq!(decoded["slots"][0]["param_a"], 4);
    assert_eq!(decoded["slots"][0]["param_b"], 7);
    assert!(f
        .recognize_with_context(&img, "niceon.eep", &DecodeContext::default())
        .unwrap()
        .is_some());

    // Stray 0x01 at slot boundary with non-zero/non-FF tail must not match Nice_On.
    let mut other = [0u8; 2048];
    other[40] = 1;
    other[1000] = 0x42;
    assert_eq!(f.decode(&other, "other.eep").unwrap()["valid"], false);
    assert!(f
        .recognize_with_context(&other, "other.eep", &DecodeContext::default())
        .unwrap()
        .is_none());
}

#[test]
fn turntablist_matches_real_capture_checksum_and_repairs_edits() {
    let f = format("Turntablist_-_DJ_Battle_Japan").unwrap();
    // Reproduce exact boot-formatted EEPROM from real capture:
    // 0xFF filled, words 0x000 and 0x06F zeroed, checksum at 0x7FE = 0xFC03 (03 fc).
    let mut img = [0xffu8; 2048];
    img[0] = 0;
    img[1] = 0;
    img[0xde] = 0;
    img[0xdf] = 0;
    img[0x7fe] = 0x03;
    img[0x7ff] = 0xfc;

    let decoded = f.decode(&img, "cart.eeprom").unwrap();
    assert_eq!(decoded["checksum_ok"], true);
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["computed_checksum"], 0xfc03);

    // Edit slot_used_mask (field 0) and repair
    f.set_field(&mut img, 0, &json!(1)).unwrap();
    assert_eq!(
        f.decode(&img, "cart.eeprom").unwrap()["checksum_ok"],
        false
    );
    f.fix(&mut img, "cart.eeprom").unwrap();
    let after = f.decode(&img, "cart.eeprom").unwrap();
    assert_eq!(after["checksum_ok"], true);
    assert_eq!(after["valid"], true);
    assert_eq!(after["slot_used_mask"], 1);
    assert_eq!(after["slots"][0]["occupied"], true);
    assert_eq!(after["slots"][1]["occupied"], false);
    assert_eq!(after["computed_checksum"], 0xfc04);
}
