//! Embed deflate-compressed definition files and compact metadata summaries.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=data");
    let mut paths: Vec<_> = fs::read_dir("data")
        .expect("definition directory")
        .map(|entry| entry.expect("definition path").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("build output"));
    let defs_dir = out_dir.join("defs");
    fs::create_dir_all(&defs_dir).expect("create defs output directory");

    let mut summaries_code = String::from("const DEFINITION_SUMMARIES: &[FormatSummary] = &[\n");
    let mut blobs_code = String::from("const DEFINITION_BLOBS: &[&[u8]] = &[\n");

    for (index, path) in paths.iter().enumerate() {
        let raw = fs::read_to_string(path).expect("read save definition");
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("parse save definition json");

        let id = parsed["id"]
            .as_str()
            .expect("save definition string id");
        let field_count = parsed["fields"]
            .as_array()
            .map_or(0, Vec::len);

        summaries_code.push_str(&format!(
            "    FormatSummary {{ id: {id:?}, media: &["
        ));
        if let Some(media) = parsed["media"].as_array() {
            for m in media {
                let kind = m["kind"].as_str().unwrap_or("unknown");
                let sizes: Vec<u64> = m["sizes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_u64)
                    .collect();
                summaries_code.push_str(&format!(
                    "MediaSummary {{ kind: {kind:?}, sizes: &{sizes:?} }}, "
                ));
            }
        }
        summaries_code.push_str(&format!("], field_count: {field_count} }},\n"));

        let minified = serde_json::to_vec(&parsed).expect("minify save definition");
        let compressed = miniz_oxide::deflate::compress_to_vec(&minified, 10);
        let blob_name = format!("{index}.deflate");
        fs::write(defs_dir.join(&blob_name), compressed).expect("write compressed definition");

        blobs_code.push_str(&format!(
            "    include_bytes!(concat!(env!(\"OUT_DIR\"), \"/defs/{blob_name}\")),\n"
        ));
    }

    summaries_code.push_str("];\n");
    blobs_code.push_str("];\n");

    let mut rust = format!("const DEFINITION_COUNT: usize = {};\n", paths.len());
    rust.push_str(&summaries_code);
    rust.push_str(&blobs_code);

    fs::write(out_dir.join("definitions.rs"), rust).expect("embedded definitions");
}
