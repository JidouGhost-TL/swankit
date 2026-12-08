use serde_json::json;
use ws_saves::{format, DecodeContext};

fn assert_blank_rejected(id: &str) {
    let fmt = format(id).expect("bundled format");
    for fill in [0x00u8, 0xffu8] {
        let mut image = [fill; 2048];
        let before = image;
        let decoded = fmt.decode(&image, "blank.eeprom").expect("decode blank");
        assert_eq!(decoded["valid"], false, "{id} accepted 0x{fill:02x} blank");
        assert!(
            fmt.recognize_with_context(&image, "blank.eeprom", &DecodeContext::default())
                .unwrap()
                .is_none(),
            "{id} recognized 0x{fill:02x} blank"
        );
        assert!(
            fmt.fix(&mut image, "blank.eeprom").is_err(),
            "{id} repaired 0x{fill:02x} blank"
        );
        assert_eq!(image, before);
    }
}

fn assert_round_trip(id: &str, valid_image: &[u8; 2048], corrupt_offsets: &[usize]) {
    let fmt = format(id).expect("bundled format");
    let decoded = fmt
        .decode(valid_image, "save.eeprom")
        .expect("decode valid");
    assert_eq!(
        decoded["valid"], true,
        "{id} valid decode failed: {decoded}"
    );
    assert!(
        fmt.recognize_with_context(valid_image, "save.eeprom", &DecodeContext::default())
            .unwrap()
            .is_some(),
        "{id} recognize failed"
    );

    let mut corrupted = *valid_image;
    for &off in corrupt_offsets {
        corrupted[off] ^= 0x55;
    }
    let bad = fmt.decode(&corrupted, "save.eeprom").expect("decode bad");
    assert_eq!(bad["valid"], false, "{id} did not reject corrupted image");

    fmt.fix(&mut corrupted, "save.eeprom").expect("repair");
    assert_eq!(
        &corrupted, valid_image,
        "{id} repair did not restore exact original image"
    );
}

#[test]
fn final_lap_2000_decode_verify_and_repair() {
    let id = "Final_Lap_2000_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    // Options block (0x0000..0x0007): 00 01 00 01 00 00 00, XOR^0x23 = 0x23
    image[0x0000..0x0008].copy_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x23]);
    assert_round_trip(id, &image, &[0x0007]);
}

#[test]
fn final_lap_special_decode_verify_and_repair() {
    let id = "Final_Lap_Special_-_GT_Formula_Machine_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    // Options block (0x0728..0x074d): default flags with XOR^0x25 = 0xa5
    image[0x072e] = 0x01;
    image[0x0732] = 0x01;
    image[0x0737] = 0x80;
    image[0x073c] = 0x01;
    image[0x073e] = 0x01;
    image[0x074d] = 0xa5;
    assert_round_trip(id, &image, &[0x074d]);
}

#[test]
fn one_piece_mezase_kaizoku_ou_decode_verify_and_repair() {
    let id = "From_TV_Animation_One_Piece_-_Mezase_Kaizoku_Ou_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    // Settings block (0x0000..0x0005): 00 00 01 00 00, XOR^0x21 = 0x20
    image[0x0000..0x0006].copy_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x20]);
    // Extras block (0x0074..0x0085): byte +0x10 = 0x88, XOR^0x21 = 0xa9
    image[0x0084] = 0x88;
    image[0x0085] = 0xa9;
    assert_round_trip(id, &image, &[0x0005, 0x0085]);

    // Edit settings_sound field via set_field and repair checksum
    let fmt = format(id).unwrap();
    let idx = fmt
        .fields
        .iter()
        .position(|f| f.name == "settings_sound")
        .unwrap();
    fmt.set_field(&mut image, idx, &json!(2)).unwrap();
    fmt.fix(&mut image, "save.eeprom").unwrap();
    let decoded = fmt.decode(&image, "save.eeprom").unwrap();
    assert_eq!(decoded["valid"], true);
    assert_eq!(decoded["fields"]["settings_sound"], 2);
}

#[test]
fn inuyasha_kagome_no_yume_nikki_decode_verify_and_repair() {
    let id = "Inuyasha_-_Kagome_no_Yume_Nikki_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    for base in [0x0000usize, 0x0400usize] {
        image[base] = 0x03;
        image[base + 1] = 0x01;
        image[base + 2] = 0x42;
        image[base + 0x2a8..base + 0x2b8].copy_from_slice(b"TOMCATSYSTEM2002");
        let sum: u16 = image[base..base + 0x2a6]
            .iter()
            .fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
        let csum = !sum;
        image[base + 0x2a6..base + 0x2a8].copy_from_slice(&csum.to_le_bytes());
    }
    assert_round_trip(id, &image, &[0x02a6, 0x06a6]);
}

#[test]
fn kinnikuman_choujin_seisenshi_decode_verify_and_repair() {
    let id = "Kinnikuman_II-Sei_-_Choujin_Seisenshi_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    let magic = b"-NIKU29-";
    for i in 0..4 {
        image[i * 4] = magic[i * 2];
        image[i * 4 + 1] = magic[i * 2 + 1];
    }
    image[0x0010] = 0x12;
    image[0x0011] = 0x34;
    image[0x0014] = 0x56;
    image[0x0015] = 0x78;
    let sum: u16 = (0..0x1e2usize).fold(0u16, |acc, i| {
        let off = 0x0010 + i * 4;
        acc.wrapping_add(u16::from(image[off]))
            .wrapping_add(u16::from(image[off + 1]))
    });
    image[0x0798..0x079a].copy_from_slice(&sum.to_le_bytes());
    assert_round_trip(id, &image, &[0x0798]);
}

#[test]
fn mikeneko_holmes_ghost_panic_decode_verify_and_repair() {
    let id = "Mikeneko_Holmes_-_Ghost_Panic_Japan";
    assert_blank_rejected(id);

    let mut image = [0u8; 2048];
    image[0x0000..0x0002].copy_from_slice(&1u16.to_le_bytes());
    // Slot 1 at 0x0014: init script_offset=0x055b, script_segment=0xe000, sig='Z' (0x5a), scene=0x0076
    let words: [u16; 8] = [
        0x055b, 0xe000, 0x0000, 0x0000, 0x0000, 0x0000, 0x005a, 0x0076,
    ];
    let mut sum = 0u16;
    for (i, w) in words.iter().enumerate() {
        image[0x0014 + i * 2..0x0014 + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
        sum = sum.wrapping_add(*w);
    }
    image[0x0014 + 16..0x0014 + 18].copy_from_slice(&sum.to_le_bytes());
    assert_round_trip(id, &image, &[0x0014 + 16]);
}
