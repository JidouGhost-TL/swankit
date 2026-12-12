use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use ws_assets::{fix_checksum, sha256_hex};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "swankit-assets-strings-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn swankit() -> Command {
    Command::new(env!("CARGO_BIN_EXE_swankit"))
}

fn ascii_charmap() -> Value {
    let entries: Vec<Value> = (0x20u8..=0x7Eu8)
        .map(|b| {
            json!({
                "bytes": format!("{b:02x}"),
                "text": (b as char).to_string()
            })
        })
        .collect();
    json!({
        "schema": "swankit-charmap/1",
        "encoding": "table",
        "entries": entries,
        "controls": [{ "code": 0, "ends": true }]
    })
}

fn write_rom_and_map(
    dir: &std::path::Path,
    bank_offset: usize,
    bank_bytes: &[u8],
    ref_at: Option<usize>,
    ptr_table: Option<(usize, &[u16])>,
    free_space: Value,
) -> (PathBuf, PathBuf) {
    let mut rom = vec![0xFFu8; 0x10000];
    rom[bank_offset..bank_offset + bank_bytes.len()].copy_from_slice(bank_bytes);
    if let Some(r) = ref_at {
        rom[r..r + 2].copy_from_slice(&(bank_offset as u16).to_le_bytes());
    }
    if let Some((pt_off, ptrs)) = ptr_table {
        for (i, &p) in ptrs.iter().enumerate() {
            rom[pt_off + i * 2..pt_off + i * 2 + 2].copy_from_slice(&p.to_le_bytes());
        }
    }
    fix_checksum(&mut rom).expect("checksum");

    let references = if let Some(r) = ref_at {
        json!([{
            "at": format!("0x{r:x}"),
            "width": 2,
            "endian": "little",
            "anchor": "file",
            "kind": "code-immediate"
        }])
    } else {
        json!([])
    };

    let map = json!({
        "schema": "swankit-asset-map/1",
        "rom": {
            "sha256": sha256_hex(&rom),
            "size": format!("0x{:x}", rom.len())
        },
        "charmaps": {
            "ascii": { "inline": ascii_charmap() }
        },
        "free_space": free_space,
        "assets": [{
            "id": "dialog.bank",
            "kind": "text",
            "offset": format!("0x{bank_offset:x}"),
            "length": bank_bytes.len(),
            "codec": "raw",
            "relations": { "charmap": "ascii" },
            "references": references,
            "references_complete": ref_at.is_some(),
            "confidence": "high"
        }]
    });

    let rom_path = dir.join("test.wsc");
    let map_path = dir.join("assets.json");
    fs::write(&rom_path, &rom).expect("write rom");
    fs::write(&map_path, serde_json::to_vec_pretty(&map).unwrap()).expect("write map");
    (rom_path, map_path)
}

#[test]
fn cli_assets_strings_help_export_and_in_place_patch() {
    let help = swankit()
        .args(["assets", "strings", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_str = String::from_utf8_lossy(&help.stdout);
    assert!(help_str.contains("swankit.strings/1"));

    let dir = temp_dir("in-place");
    let bank = b"HELLO\0\0\0WORLD\0TEST\0\0";
    let (rom_path, map_path) = write_rom_and_map(&dir, 0x1000, bank, None, None, json!([]));

    // 1. Export to stdout
    let stdout_export = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "dialog.bank",
        ])
        .output()
        .unwrap();
    assert!(
        stdout_export.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stdout_export.stderr)
    );
    let doc: Value = serde_json::from_slice(&stdout_export.stdout).unwrap();
    assert_eq!(doc["schema"], "swankit.strings/1");
    assert_eq!(doc["asset_id"], "dialog.bank");
    assert_eq!(doc["records"].as_array().unwrap().len(), 3);
    assert_eq!(doc["records"][0]["rom_offset"], "0x1000");
    assert_eq!(doc["records"][0]["max_bytes"], 7);
    assert_eq!(doc["records"][0]["orig"], "HELLO");

    // 2. Export to file with --json receipt
    let exported_path = dir.join("dialog.strings.json");
    let file_export = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "dialog.bank",
            "--output",
            exported_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(file_export.status.success());
    let receipt: Value = serde_json::from_slice(&file_export.stdout).unwrap();
    assert_eq!(receipt["schema"], "swankit.strings/1");
    assert_eq!(receipt["records"], 3);

    // 3. Partial in-place patch via `assets replace --from`
    let patch_path = dir.join("edit.strings.json");
    fs::write(
        &patch_path,
        serde_json::to_vec_pretty(&json!({
            "schema": "swankit.strings/1",
            "asset_id": "dialog.bank",
            "mode": "in-place",
            "pad": "nul",
            "records": [
                { "index": 0, "text": "HI", "pad": "space" },
                { "index": 2, "text": "OK" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let patched_rom = dir.join("patched.wsc");
    let rep = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "dialog.bank",
            "--from",
            patch_path.to_str().unwrap(),
            "-o",
            patched_rom.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep.stderr)
    );
    let out_bytes = fs::read(&patched_rom).unwrap();
    assert_eq!(
        &out_bytes[0x1000..0x1000 + bank.len()],
        b"HI     \0WORLD\0OK\0\0\0\0"
    );

    // 4. Overflow rejected cleanly
    let overflow_path = dir.join("overflow.strings.json");
    fs::write(
        &overflow_path,
        serde_json::to_vec_pretty(&json!({
            "schema": "swankit.strings/1",
            "mode": "in-place",
            "records": [{ "index": 1, "text": "OVERFLOWING" }]
        }))
        .unwrap(),
    )
    .unwrap();
    let bad = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "dialog.bank",
            "--from",
            overflow_path.to_str().unwrap(),
            "-o",
            dir.join("never.wsc").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let err_str = String::from_utf8_lossy(&bad.stderr);
    assert!(err_str.contains("index 1"));
    assert!(err_str.contains("encoded_bytes=11"));
    assert!(err_str.contains("max_bytes=5"));
}

#[test]
fn cli_sequential_repack_and_replace_batch_with_strings_json() {
    let dir = temp_dir("repack-batch");
    let bank = b"AA\0\0\0\0BB\0\0\0\0"; // 12 bytes
    let (rom_path, map_path) = write_rom_and_map(
        &dir,
        0x1000,
        bank,
        Some(0x0200),
        Some((0x0300, &[0x1000, 0x1006])),
        json!([{ "offset": "0x5000", "length": "0x100", "fill": "0xff" }]),
    );

    // 1. Repack + relocation + pointer_table rewrite via `assets replace`
    let repack_path = dir.join("repack.strings.json");
    fs::write(
        &repack_path,
        serde_json::to_vec_pretty(&json!({
            "schema": "swankit.strings/1",
            "mode": "repack",
            "pointer_table": {
                "offset": "0x300",
                "width": 2,
                "endian": "little",
                "base": "0x0"
            },
            "records": [
                { "index": 0, "text": "LONG_FIRST" },
                { "index": 1, "text": "LONG_SECOND" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let repack_rom = dir.join("repacked.wsc");
    let repack_map = dir.join("repacked.map.json");
    let out = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "dialog.bank",
            "--from",
            repack_path.to_str().unwrap(),
            "-o",
            repack_rom.to_str().unwrap(),
            "--map-out",
            repack_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let repacked = fs::read(&repack_rom).unwrap();
    assert_eq!(&repacked[0x5000..0x5017], b"LONG_FIRST\0LONG_SECOND\0");
    assert_eq!(
        u16::from_le_bytes([repacked[0x200], repacked[0x201]]),
        0x5000
    );
    assert_eq!(
        u16::from_le_bytes([repacked[0x300], repacked[0x301]]),
        0x5000
    );
    assert_eq!(
        u16::from_le_bytes([repacked[0x302], repacked[0x303]]),
        0x500b
    );

    // 2. `assets replace-batch` with `.strings.json` input (sequential relocation)
    let seq_path = dir.join("seq.strings.json");
    fs::write(
        &seq_path,
        serde_json::to_vec_pretty(&json!({
            "schema": "swankit.strings/1",
            "mode": "sequential",
            "records": [
                { "index": 0, "text": "EXPANDED_RECORD_ZERO" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let spec_path = dir.join("batch.json");
    fs::write(
        &spec_path,
        serde_json::to_vec_pretty(&json!([
            { "id": "dialog.bank", "input": "seq.strings.json" }
        ]))
        .unwrap(),
    )
    .unwrap();
    let batch_rom = dir.join("batch.wsc");
    let batch_out = swankit()
        .args([
            "assets",
            "replace-batch",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--spec",
            spec_path.to_str().unwrap(),
            "-o",
            batch_rom.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        batch_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&batch_out.stderr)
    );
    let batched = fs::read(&batch_rom).unwrap();
    let expected = b"EXPANDED_RECORD_ZERO\0\0\0\0BB\0\0\0\0";
    assert_eq!(&batched[0x5000..0x5000 + expected.len()], expected);
    assert_eq!(u16::from_le_bytes([batched[0x200], batched[0x201]]), 0x5000);
}

#[test]
fn cli_assets_strings_creates_missing_parent_dirs_and_handles_text_data_table() {
    let dir = temp_dir("nested-and-data-table");
    let mut rom = vec![0xFFu8; 0x10000];
    let bank_off = 0x1000usize;
    let bank = b"ALPHA\0\0\0BETA\0";
    rom[bank_off..bank_off + bank.len()].copy_from_slice(bank);
    fix_checksum(&mut rom).expect("checksum");

    let map = json!({
        "schema": "formatkit.asset-map.v1",
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [{
            "id": "table.strings",
            "offset": bank_off,
            "size": bank.len(),
            "status": "mapped",
            "format_id": "ws.text.shift-jis",
            "mapping": {
                "kind": "opaque",
                "inner_format": "data-table",
                "opaque_class": "table"
            }
        }]
    });
    let rom_path = dir.join("test.wsc");
    let map_path = dir.join("map.json");
    fs::write(&rom_path, &rom).unwrap();
    fs::write(&map_path, serde_json::to_vec_pretty(&map).unwrap()).unwrap();

    // Bug 3 + Bug 2: nested output directory does not exist yet, and target entry is
    // format_id ws.text.shift-jis with inner_format data-table.
    let nested_out = dir.join("nested").join("edited").join("out.strings.json");
    assert!(!nested_out.parent().unwrap().exists());
    let export = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "table.strings",
            "--output",
            nested_out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(nested_out.is_file());
    let mut doc: Value = serde_json::from_slice(&fs::read(&nested_out).unwrap()).unwrap();
    assert_eq!(doc["records"][0]["text"], "ALPHA");
    assert_eq!(doc["records"][1]["text"], "BETA");

    doc["records"][0]["text"] = json!("NEW");
    fs::write(&nested_out, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let patched_rom = dir.join("patched.wsc");
    let patched_map = dir.join("patched-map.json");
    let rep = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "table.strings",
            "--from",
            nested_out.to_str().unwrap(),
            "-o",
            patched_rom.to_str().unwrap(),
            "--map-out",
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep.stderr)
    );

    let verify = swankit()
        .args([
            "assets",
            "verify",
            patched_rom.to_str().unwrap(),
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn cli_compressed_lzss12_ext_shorter_replace_map_out_verifies_and_extracts() {
    let dir = temp_dir("lzss12-ext-shorter");
    let mut rom = vec![0xFFu8; 0x10000];
    let asset_off = 0x2000usize;
    let orig_decoded: Vec<u8> = (0..512u32).map(|i| ((i * 59 + 7) & 0xFF) as u8).collect();
    let orig_compressed =
        swankit::compress::lzss_12_ext::encode(&orig_decoded).expect("compress orig");
    let new_decoded = vec![0x11u8; orig_decoded.len()];
    let new_compressed =
        swankit::compress::lzss_12_ext::encode(&new_decoded).expect("compress new");
    assert!(new_compressed.len() < orig_compressed.len());

    rom[asset_off..asset_off + orig_compressed.len()].copy_from_slice(&orig_compressed);
    fix_checksum(&mut rom).expect("checksum");

    let map = json!({
        "schema": "swankit-asset-map/1",
        "rom": {
            "sha256": sha256_hex(&rom),
            "size": format!("0x{:x}", rom.len())
        },
        "assets": [{
            "id": "compressed.blob",
            "kind": "data-table",
            "offset": format!("0x{asset_off:x}"),
            "length": orig_compressed.len(),
            "codec": "ws-lzss-12-ext",
            "codec_params": {
                "decoded_length": orig_decoded.len()
            }
        }]
    });
    let rom_path = dir.join("orig.ws");
    let map_path = dir.join("orig-map.json");
    let payload_path = dir.join("new.bin");
    fs::write(&rom_path, &rom).unwrap();
    fs::write(&map_path, serde_json::to_vec_pretty(&map).unwrap()).unwrap();
    fs::write(&payload_path, &new_decoded).unwrap();

    let patched_rom = dir.join("patched.ws");
    let patched_map = dir.join("patched-map.json");
    let rep = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "compressed.blob",
            "--from",
            payload_path.to_str().unwrap(),
            "-o",
            patched_rom.to_str().unwrap(),
            "--map-out",
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep.stderr)
    );

    let verify = swankit()
        .args([
            "assets",
            "verify",
            patched_rom.to_str().unwrap(),
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verify stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&verify.stderr),
        String::from_utf8_lossy(&verify.stdout)
    );

    let extract_dir = dir.join("extracted");
    let extract = swankit()
        .args([
            "assets",
            "extract",
            patched_rom.to_str().unwrap(),
            patched_map.to_str().unwrap(),
            extract_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        extract.status.success(),
        "extract stderr: {}",
        String::from_utf8_lossy(&extract.stderr)
    );
}

#[test]
fn cli_assets_strings_handles_opaque_other_text_and_rejects_non_text_opaque() {
    let dir = temp_dir("opaque-other-text");
    let mut rom = vec![0xFFu8; 0x10000];
    let text_off = 0x1000usize;
    let text_bank = b"ONE\0\0TWO\0";
    rom[text_off..text_off + text_bank.len()].copy_from_slice(text_bank);
    let raw_off = 0x1200usize;
    let raw_blob = b"RAW\0BYTES\0";
    rom[raw_off..raw_off + raw_blob.len()].copy_from_slice(raw_blob);
    fix_checksum(&mut rom).expect("checksum");

    let map = json!({
        "schema": "formatkit.asset-map.v1",
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "opaque.text",
                "offset": text_off,
                "size": text_bank.len(),
                "status": "mapped",
                "format_id": "ws.text.shift-jis",
                "mapping": {
                    "kind": "opaque",
                    "inner_format": "other",
                    "opaque_class": "other"
                }
            },
            {
                "id": "opaque.raw",
                "offset": raw_off,
                "size": raw_blob.len(),
                "status": "mapped",
                "format_id": "ws.data.raw",
                "mapping": {
                    "kind": "opaque",
                    "inner_format": "other",
                    "opaque_class": "other"
                }
            }
        ]
    });
    let rom_path = dir.join("test.wsc");
    let map_path = dir.join("map.json");
    fs::write(&rom_path, &rom).unwrap();
    fs::write(&map_path, serde_json::to_vec_pretty(&map).unwrap()).unwrap();

    // Non-text opaque entry is rejected.
    let bad = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "opaque.raw",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());

    // Opaque entry with ws.text.shift-jis exports, patches, and verifies.
    let strings_path = dir.join("opaque.strings.json");
    let export = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "opaque.text",
            "--output",
            strings_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let mut doc: Value = serde_json::from_slice(&fs::read(&strings_path).unwrap()).unwrap();
    assert_eq!(doc["records"][0]["text"], "ONE");
    assert_eq!(doc["records"][1]["text"], "TWO");
    assert!(doc.get("terminator").is_none());

    doc["records"][0]["text"] = json!("FOUR");
    fs::write(&strings_path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let patched_rom = dir.join("patched.wsc");
    let patched_map = dir.join("patched-map.json");
    let rep = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "opaque.text",
            "--from",
            strings_path.to_str().unwrap(),
            "-o",
            patched_rom.to_str().unwrap(),
            "--map-out",
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep.stderr)
    );
    let patched_bytes = fs::read(&patched_rom).unwrap();
    assert_eq!(
        &patched_bytes[text_off..text_off + text_bank.len()],
        b"FOUR\0TWO\0"
    );

    let verify = swankit()
        .args([
            "assets",
            "verify",
            patched_rom.to_str().unwrap(),
            patched_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn cli_assets_strings_custom_terminator_ff_and_ffff_round_trip() {
    let dir = temp_dir("custom-terminator");
    let mut rom = vec![0x00u8; 0x10000];
    let bank_ff_off = 0x1000usize;
    let bank_ff = b"START\xFF\xFFQUIT\xFF";
    rom[bank_ff_off..bank_ff_off + bank_ff.len()].copy_from_slice(bank_ff);

    let bank_ffff_off = 0x1200usize;
    let bank_ffff = b"ABCD\xFF\xFF\xFF\xFFEFGH\xFF\xFF";
    rom[bank_ffff_off..bank_ffff_off + bank_ffff.len()].copy_from_slice(bank_ffff);
    fix_checksum(&mut rom).expect("checksum");

    let map = json!({
        "schema": "formatkit.asset-map.v1",
        "schema_version": 1,
        "kit": "swankit",
        "media": {
            "kind": "flat-rom",
            "fingerprint": { "rom_sha256": sha256_hex(&rom) },
            "total_bytes": rom.len()
        },
        "entries": [
            {
                "id": "menu.ff",
                "offset": bank_ff_off,
                "size": bank_ff.len(),
                "status": "mapped",
                "format_id": "ws.text.ascii",
                "mapping": { "kind": "opaque", "inner_format": "other" }
            },
            {
                "id": "menu.ffff",
                "offset": bank_ffff_off,
                "size": bank_ffff.len(),
                "status": "mapped",
                "format_id": "ws.text.ascii",
                "mapping": { "kind": "opaque", "inner_format": "other" }
            }
        ]
    });
    let rom_path = dir.join("test.wsc");
    let map_path = dir.join("map.json");
    fs::write(&rom_path, &rom).unwrap();
    fs::write(&map_path, serde_json::to_vec_pretty(&map).unwrap()).unwrap();

    // Reject invalid terminator values cleanly.
    for bad in ["", "f", "fff", "010203", "zz"] {
        let res = swankit()
            .args([
                "assets",
                "strings",
                rom_path.to_str().unwrap(),
                map_path.to_str().unwrap(),
                "--id",
                "menu.ff",
                "--terminator",
                bad,
            ])
            .output()
            .unwrap();
        assert!(!res.status.success(), "expected {bad:?} to fail");
    }

    // 1-byte --terminator ff round-trip
    let ff_json = dir.join("menu_ff.strings.json");
    let export_ff = swankit()
        .args([
            "assets",
            "strings",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "menu.ff",
            "--terminator",
            "ff",
            "--output",
            ff_json.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        export_ff.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export_ff.stderr)
    );
    let mut doc_ff: Value = serde_json::from_slice(&fs::read(&ff_json).unwrap()).unwrap();
    assert_eq!(doc_ff["terminator"], "ff");
    assert_eq!(doc_ff["records"][0]["text"], "START");
    assert_eq!(doc_ff["records"][0]["max_bytes"], 6);
    assert_eq!(doc_ff["records"][1]["text"], "QUIT");

    doc_ff["records"][0]["text"] = json!("GO");
    fs::write(&ff_json, serde_json::to_vec_pretty(&doc_ff).unwrap()).unwrap();

    let rom_after_ff = dir.join("after_ff.wsc");
    let map_after_ff = dir.join("after_ff-map.json");
    let rep_ff = swankit()
        .args([
            "assets",
            "replace",
            rom_path.to_str().unwrap(),
            map_path.to_str().unwrap(),
            "--id",
            "menu.ff",
            "--from",
            ff_json.to_str().unwrap(),
            "-o",
            rom_after_ff.to_str().unwrap(),
            "--map-out",
            map_after_ff.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep_ff.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep_ff.stderr)
    );
    let after_ff_bytes = fs::read(&rom_after_ff).unwrap();
    assert_eq!(
        &after_ff_bytes[bank_ff_off..bank_ff_off + bank_ff.len()],
        b"GO\xFF\xFF\xFF\xFF\xFFQUIT\xFF"
    );

    // 2-byte --terminator 0xffff round-trip
    let ffff_json = dir.join("menu_ffff.strings.json");
    let export_ffff = swankit()
        .args([
            "assets",
            "strings",
            rom_after_ff.to_str().unwrap(),
            map_after_ff.to_str().unwrap(),
            "--id",
            "menu.ffff",
            "--terminator",
            "0xffff",
            "--output",
            ffff_json.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        export_ffff.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export_ffff.stderr)
    );
    let mut doc_ffff: Value = serde_json::from_slice(&fs::read(&ffff_json).unwrap()).unwrap();
    assert_eq!(doc_ffff["terminator"], "ffff");
    assert_eq!(doc_ffff["records"][0]["text"], "ABCD");
    assert_eq!(doc_ffff["records"][0]["max_bytes"], 6);
    assert_eq!(doc_ffff["records"][1]["text"], "EFGH");

    doc_ffff["records"][0]["text"] = json!("XY");
    fs::write(&ffff_json, serde_json::to_vec_pretty(&doc_ffff).unwrap()).unwrap();

    let rom_after_ffff = dir.join("after_ffff.wsc");
    let map_after_ffff = dir.join("after_ffff-map.json");
    let rep_ffff = swankit()
        .args([
            "assets",
            "replace",
            rom_after_ff.to_str().unwrap(),
            map_after_ff.to_str().unwrap(),
            "--id",
            "menu.ffff",
            "--from",
            ffff_json.to_str().unwrap(),
            "-o",
            rom_after_ffff.to_str().unwrap(),
            "--map-out",
            map_after_ffff.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rep_ffff.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rep_ffff.stderr)
    );
    let after_ffff_bytes = fs::read(&rom_after_ffff).unwrap();
    assert_eq!(
        &after_ffff_bytes[bank_ffff_off..bank_ffff_off + bank_ffff.len()],
        b"XY\xFF\xFF\xFF\xFF\xFF\xFFEFGH\xFF\xFF"
    );

    let verify = swankit()
        .args([
            "assets",
            "verify",
            rom_after_ffff.to_str().unwrap(),
            map_after_ffff.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}
