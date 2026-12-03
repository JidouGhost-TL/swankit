use serde_json::json;
use ws_saves::format;

#[test]
fn chocobo_decode_and_fix_round_trip() {
    let f = format("Chocobo_no_Fushigi_na_Dungeon_for_WonderSwan_Japan_Rev_3").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    img[0x75b0..0x75b4].copy_from_slice(b"n_c1");
    img[0x75b7] = 0x40;
    img[0x7f0c..0x7f0e].copy_from_slice(&0x1234u16.to_le_bytes());
    let dec = f.decode(&img, "save.sram").unwrap();
    assert_eq!(dec["valid"], true);
    assert_eq!(dec["normal_magic_ok"], true);
    assert_eq!(dec["suspend_magic_ok"], false);
    assert_eq!(dec["saved_var_733c"], 0x1234);

    // Repair refreshes presence mask 0x75b4 to match signatures
    f.fix(&mut img, "save.sram").unwrap();
    assert_eq!(img[0x75b4], 1);
    assert_eq!(f.decode(&img, "save.sram").unwrap()["presence_mask"], 1);
}

#[test]
fn dark_eyes_decode_corrupt_and_fix_round_trip() {
    let f = format("Dark_Eyes_-_Battle_Gate_Japan").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    img[0x6c00] = 0xa5;
    img[0x6c02..0x6c0a].copy_from_slice(b"BATLEGAT");
    img[0x6c0a] = 0x00;
    img[0x6c0b] = 0x00; // intentionally wrong inverse
    img[0x6f5a] = 0x07;
    img[0x709a..0x709e].copy_from_slice(&0x5c67_02adu32.to_le_bytes());

    let bad = f.decode(&img, "bad.sram").unwrap();
    assert_eq!(bad["valid"], false);
    assert_eq!(bad["slots"][0]["checksum_ok"], false);
    assert_eq!(bad["slots"][0]["flags_ok"], false);

    f.fix(&mut img, "bad.sram").unwrap();
    let ok = f.decode(&img, "fixed.sram").unwrap();
    assert_eq!(ok["valid"], true);
    assert_eq!(ok["slots"][0]["checksum_ok"], true);
    assert_eq!(ok["slots"][0]["flags_ok"], true);
    assert_eq!(ok["slots"][0]["progress_0"], 7);
    assert_eq!(ok["slots"][0]["rng_seed"], 0x5c67_02adu64);
}

#[test]
fn inuyasha_sengoku_nikki_crc16_kermit_round_trip() {
    let f = format("Inuyasha_-_Kagome_no_Sengoku_Nikki_Japan").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    img[0x6000] = 0x02;
    img[0x6001..0x6003].copy_from_slice(&0x055cu16.to_le_bytes());
    img[0x6003..0x6012].copy_from_slice(b"InuyashaSengoku");
    img[0x6021] = 1;
    img[0x655f] = 0x03;

    // Wrong CRC initially
    assert_eq!(f.decode(&img, "bad.sram").unwrap()["valid"], false);

    // Fix computes CRC-16/KERMIT
    f.fix(&mut img, "bad.sram").unwrap();
    let ok = f.decode(&img, "fixed.sram").unwrap();
    assert_eq!(ok["valid"], true);
    assert_eq!(ok["checksum_ok"], true);
    assert_eq!(ok["title_ok"], true);

    // Flip a payload byte -> must fail CRC
    img[0x6021] ^= 0xff;
    assert_eq!(f.decode(&img, "corrupt.sram").unwrap()["checksum_ok"], false);
}

#[test]
fn meitantei_conan_majutsushi_blocks_and_fix_round_trip() {
    let f = format("Meitantei_Conan_-_Majutsushi_no_Chousenjou_Japan").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    for base in [0x0000usize, 0x0300, 0x0600, 0x0900] {
        img[base + 0x2fe..base + 0x300].copy_from_slice(&0x4728u16.to_le_bytes());
    }
    img[0x00f3] = 0x12;
    img[0x03f3] = 0x12;
    assert_eq!(f.decode(&img, "bad.sram").unwrap()["blocks"][0]["checksum_ok"], false);

    f.fix(&mut img, "bad.sram").unwrap();
    let ok = f.decode(&img, "fixed.sram").unwrap();
    assert_eq!(ok["valid"], true);
    for i in 0..4 {
        assert_eq!(ok["blocks"][i]["valid"], true);
    }
    assert_eq!(ok["blocks"][0]["scenario_index"], 0x12);
}

#[test]
fn rainbow_islands_decode_and_field_edit() {
    let f = format("Rainbow_Islands_-_Putty_s_Party_Japan").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    img[0..15].copy_from_slice(b"Rbw0508_Ver1.00");
    img[0x208..0x20c].copy_from_slice(&[1, 1, 1, 1]);
    img[0x222..0x224].copy_from_slice(&[0x23, 0x23]);

    f.set_field(&mut img, 1, &json!(1)).unwrap(); // progress_018a
    let dec = f.decode(&img, "save.sram").unwrap();
    assert_eq!(dec["valid"], true);
    assert_eq!(dec["progress_018a"], 1);
    assert_eq!(dec["init_opts_0208"], json!([1, 1, 1, 1]));
    f.fix(&mut img, "save.sram").unwrap();
    assert_eq!(f.decode(&img, "save.sram").unwrap()["valid"], true);
}

#[test]
fn sd_gundam_gashapon_senki_decode_and_fix_round_trip() {
    let f = format("SD_Gundam_Gashapon_Senki_-_Episode_1_Japan").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    let magic = b"SD-GUNDAM EP1---";
    img[0x0000..0x0010].copy_from_slice(magic);
    img[0x0012..0x0022].copy_from_slice(magic);
    img[0x0022..0x0024].copy_from_slice(&1u16.to_le_bytes());
    img[0x0026..0x0036].copy_from_slice(magic);
    img[0x0038] = 0xff;
    img[0x1cf6..0x1d06].copy_from_slice(magic);
    img[0x1d08] = 0xff;
    img[0x39c4] = 1;
    img[0x39c7..0x39d6].fill(b' ');

    assert_eq!(f.decode(&img, "bad.sram").unwrap()["valid"], false);
    f.fix(&mut img, "bad.sram").unwrap();
    let ok = f.decode(&img, "fixed.sram").unwrap();
    assert_eq!(ok["valid"], true);
    assert_eq!(ok["options"]["valid"], true);
    assert_eq!(ok["slots"][0]["valid"], true);
    assert_eq!(ok["slots"][1]["valid"], true);
    assert_eq!(ok["download_menu_flag"], 1);
}

#[test]
fn vaitz_blade_dual_checksum_decode_and_fix_round_trip() {
    let f = format("Vaitz_Blade_Japan_Rev_1").unwrap();
    let blank = vec![0u8; 32768];
    assert_eq!(f.decode(&blank, "blank.sram").unwrap()["valid"], false);

    let mut img = vec![0u8; 32768];
    img[0x157b..0x158b].copy_from_slice(b"VaitzBlade 0504 ");
    img[0x24ec..0x24ee].copy_from_slice(&0x0321u16.to_le_bytes());
    img[0x24f6] = 0x05;

    assert_eq!(f.decode(&img, "bad.sram").unwrap()["valid"], false);
    f.fix(&mut img, "bad.sram").unwrap();
    let ok = f.decode(&img, "fixed.sram").unwrap();
    assert_eq!(ok["valid"], true);
    assert_eq!(ok["slots"][0]["sum16_ok"], true);
    assert_eq!(ok["slots"][0]["xor8_ok"], true);
    assert_eq!(ok["slots"][0]["saved_var_03a4"], 0x0321);
    assert_eq!(ok["slots"][0]["saved_flags_4b34"], 5);

    // Corrupting a payload byte must break both sum16 and xor8
    img[0x1600] ^= 0x55;
    let corrupt = f.decode(&img, "corrupt.sram").unwrap();
    assert_eq!(corrupt["slots"][0]["sum16_ok"], false);
    assert_eq!(corrupt["slots"][0]["xor8_ok"], false);
}
