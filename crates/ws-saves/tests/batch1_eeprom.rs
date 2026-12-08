use serde_json::json;
use ws_saves::format;

#[test]
fn magical_drop_internal_eeprom_decode_and_repair() {
    let f = format("Magical_Drop_for_WonderSwan_Japan").unwrap();
    let blank = [0u8; 128];
    assert_eq!(f.decode(&blank, "boot.ieep").unwrap()["valid"], false);

    let mut img = [0u8; 128];
    img[0..7].copy_from_slice(&[0, 6, 6, 6, 6, 6, 6]);
    img[12..14].copy_from_slice(&0x0005u16.to_le_bytes());
    img[14] = 2; // version_magic
    img[15] = 0x40; // button layout toggle
    img[16..20].copy_from_slice(&[0x00, 0x12, 0x34, 0x50]); // packed BCD
    img[20] = 5; // rank_or_stage <= 24
    img[21] = 0x12; // mode nibbles (1, 2)
    img[22] = 0x42; // extra_bcd
    let decoded = f.decode(&img, "save.ieep").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["option_flags"], 0x40);
    assert_eq!(decoded["fields"]["rank_or_stage"], 5);

    let rank_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "rank_or_stage")
        .unwrap();
    f.set_field(&mut img, rank_idx, &json!(12)).unwrap();
    let updated = f.decode(&img, "save.ieep").unwrap();
    assert_eq!(updated["valid"], true);
    assert_eq!(updated["fields"]["rank_or_stage"], 12);
}

#[test]
fn mingle_magnet_internal_eeprom_decode_and_edit() {
    let f = format("Mingle_Magnet_Japan_En_Ja_Rev_1").unwrap();
    let blank = [0u8; 128];
    assert_eq!(f.decode(&blank, "boot.ieep").unwrap()["valid"], false);

    let mut img = [0u8; 128];
    img[12..14].copy_from_slice(&0x0022u16.to_le_bytes());
    img[14..16].copy_from_slice(&50u16.to_le_bytes());
    img[16..18].copy_from_slice(&8u16.to_le_bytes());
    let decoded = f.decode(&img, "save.ieep").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["high_score"], 50);
    assert_eq!(decoded["fields"]["progress_flags"], 8);

    let hs_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "high_score")
        .unwrap();
    f.set_field(&mut img, hs_idx, &json!(1234)).unwrap();
    assert_eq!(
        f.decode(&img, "save.ieep").unwrap()["fields"]["high_score"],
        1234
    );
}

#[test]
fn golden_axe_cart_eeprom_decode_and_repair() {
    let f = format("Golden_Axe_Japan").unwrap();
    let blank = [0u8; 128];
    assert_eq!(f.decode(&blank, "boot.eeprom").unwrap()["valid"], false);

    let mut img = [0u8; 128];
    img[0..16].copy_from_slice(b"GOLDEN AXE      ");
    img[36] = 3;
    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["setting_0188"], 3);

    img[0] = b'X';
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], false);
    assert!(f.fix(&mut img, "save.eeprom").is_err());
    img[0] = b'G';
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], true);
}

#[test]
fn puzzle_bobble_cart_eeprom_decode_and_repair() {
    let f = format("Puzzle_Bobble_Japan").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );
    assert_eq!(
        f.decode(&[0xffu8; 128], "blank.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    img[0x12..0x14].copy_from_slice(&0x02d5u16.to_le_bytes());
    img[0x15] = 2;
    img[0x7a] = 2;
    img[0x7b] = 1;
    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["best_score_lo"], 0x02d5);
    assert_eq!(decoded["fields"]["best_round"], 2);
    assert_eq!(decoded["fields"]["difficulty"], 1);

    let diff_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "difficulty")
        .unwrap();
    f.set_field(&mut img, diff_idx, &json!(2)).unwrap();
    let updated = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(updated["valid"], true);
    assert_eq!(updated["fields"]["difficulty"], 2);
}

#[test]
fn raku_jongg_cart_eeprom_three_block_xor_checksums() {
    let f = format("Raku_Jongg_Japan").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    img[20..24].copy_from_slice(&1000u32.to_le_bytes());
    img[24..28].copy_from_slice(&2u32.to_le_bytes());
    img[0x60..0x62].copy_from_slice(&0x8888u16.to_le_bytes());
    f.fix(&mut img, "save.eeprom").unwrap();

    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["checksum_ok"], true);
    assert_eq!(decoded["fields"]["record_1_score"], 1000);
    assert_eq!(img[0x67], 0x21);
    assert_eq!(img[0x79], 0x21);

    // Edit score, verify checksum fails, repair, verify passes.
    let score_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "record_1_score")
        .unwrap();
    f.set_field(&mut img, score_idx, &json!(2500)).unwrap();
    assert_eq!(
        f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"],
        false
    );
    f.fix(&mut img, "save.eeprom").unwrap();
    assert_eq!(f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"], true);
    assert_eq!(
        f.decode(&img, "save.eeprom").unwrap()["fields"]["record_1_score"],
        2500
    );
}

#[test]
fn shin_nihon_pro_wrestling_cart_eeprom_word_sum_checksum() {
    let f = format("Shin_Nihon_Pro_Wrestling_-_Toukon_Retsuden_Japan_Rev_1").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    img[0..2].copy_from_slice(&1u16.to_le_bytes());
    img[2] = 0;
    img[3..5].copy_from_slice(&0x0a00u16.to_le_bytes());
    f.fix(&mut img, "save.eeprom").unwrap();

    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["checksum_ok"], true);
    assert_eq!(decoded["fields"]["ranking_1_score"], 0x0a00);

    let score_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "ranking_1_score")
        .unwrap();
    f.set_field(&mut img, score_idx, &json!(0x1234)).unwrap();
    assert_eq!(
        f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"],
        false
    );
    f.fix(&mut img, "save.eeprom").unwrap();
    assert_eq!(f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"], true);
}

#[test]
fn slither_link_cart_eeprom_decode_and_repair() {
    let f = format("Slither_Link_Japan").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    img[0..12].copy_from_slice(&[
        0x1e, 0x19, 0x17, 0x0d, 0x0b, 0x1e, 0x1d, 0x23, 0x1d, 0x1e, 0x0f, 0x17,
    ]);
    img[0x66..0x68].copy_from_slice(&3600u16.to_le_bytes());
    img[0x68..0x6a].copy_from_slice(&12u16.to_le_bytes());
    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["best_time_seconds"], 3600);
    assert_eq!(decoded["fields"]["clear_count"], 12);

    img[0] = 0;
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], false);
    assert!(f.fix(&mut img, "save.eeprom").is_err());
    img[0] = 0x1e;
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], true);
}

#[test]
fn tetsujin_28_gou_cart_eeprom_word_sum_checksum() {
    let f = format("Tetsujin_28_Gou_Japan").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    for w in 0u16..8 {
        img[(w as usize) * 2..(w as usize) * 2 + 2].copy_from_slice(&w.to_le_bytes());
    }
    img[0x10..0x15].copy_from_slice(&[0x6e, 0x01, 0x01, 0x05, 0x0a]);
    img[0x19] = 1;
    f.fix(&mut img, "save.eeprom").unwrap();

    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["checksum_ok"], true);
    assert_eq!(decoded["fields"]["checksum"], 0x0779);

    let scene_idx = f
        .fields
        .iter()
        .position(|fld| fld.name == "scene_id")
        .unwrap();
    f.set_field(&mut img, scene_idx, &json!(12)).unwrap();
    assert_eq!(
        f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"],
        false
    );
    f.fix(&mut img, "save.eeprom").unwrap();
    assert_eq!(f.verify(&img, "save.eeprom").unwrap()["/checksum_ok"], true);
    assert_eq!(
        f.decode(&img, "save.eeprom").unwrap()["fields"]["scene_id"],
        12
    );
}

#[test]
fn tonpuusou_cart_eeprom_decode_and_repair() {
    let f = format("Tonpuusou_Japan").unwrap();
    assert_eq!(
        f.decode(&[0u8; 128], "boot.eeprom").unwrap()["valid"],
        false
    );

    let mut img = [0u8; 128];
    for (i, ch) in b"TONPUSOU".iter().enumerate() {
        img[i * 2] = *ch;
    }
    img[54..56].copy_from_slice(&1500u16.to_le_bytes());
    img[60..62].copy_from_slice(&1u16.to_le_bytes());
    let decoded = f.decode(&img, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["rating"], 1500);
    assert_eq!(decoded["fields"]["match_in_progress"], 1);

    // Corrupting the signature invalidates the image.
    img[0] = b'X';
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], false);
    assert!(f.fix(&mut img, "save.eeprom").is_err());
    img[0] = b'T';
    assert_eq!(f.decode(&img, "save.eeprom").unwrap()["valid"], true);
}
