//! Assemble a full AURILEX segment from Phase-3 fixtures (M2 writer).
//!
//! ```text
//! cargo run -p auri-static-store --example v8_aurilex_write -- \
//!   --fixture data/v8-wm-probe --out /tmp/segment.alx
//! ```
//!
//! Does **not** reimplement Wavelet Matrix — reuses prepared `wm.bin` / `rank_to_lex.u32`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use auri_static_store::aurilex::{
    content_identity, directory_bytes_stable, open_mapped, write_segment, FileHeaderV1,
    FixturePayloads, WriteOptions,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut fixture = PathBuf::from("data/v8-wm-probe");
    let mut out = PathBuf::from("data/v8-wm-probe/phase3/segment.alx");
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--fixture" => {
                fixture = PathBuf::from(args.next().ok_or("--fixture needs path")?);
            }
            "--out" => {
                out = PathBuf::from(args.next().ok_or("--out needs path")?);
            }
            other => return Err(format!("unknown arg {other}")),
        }
    }

    let p3 = fixture.join("phase3");
    let table = fs::read(p3.join("section_table.bin")).map_err(|e| e.to_string())?;
    directory_bytes_stable(&table).map_err(|e| e.to_string())?;

    let layout: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(p3.join("segment_layout.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let sections = layout["sections"]
        .as_array()
        .ok_or("sections array")?
        .clone();

    let mut payloads = FixturePayloads::default();
    for s in &sections {
        let ty = s["section_type"].as_u64().ok_or("section_type")? as u32;
        if s["generated"].as_bool().unwrap_or(false) {
            continue;
        }
        let payload = s["payload"].as_str().ok_or("payload")?;
        payloads
            .load_file(ty, &p3, payload)
            .map_err(|e| e.to_string())?;
    }

    let meta: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture.join("meta.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let n = meta["records_after_dedup"].as_u64().unwrap_or(0);

    let mut header = FileHeaderV1::default();
    header.record_count = n;
    header.code_count = n;
    header.generation = 1;
    header.build_timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (segment_uuid, dataset_uuid) = content_identity(&table, &payloads);
    header.segment_uuid = segment_uuid;
    header.dataset_uuid = dataset_uuid;

    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let written = write_segment(
        &out,
        &table,
        &payloads,
        WriteOptions {
            header,
            fill_checksum: true,
            fill_footer: true,
        },
    )
    .map_err(|e| e.to_string())?;

    let view = open_mapped(&out).map_err(|e| e.to_string())?;
    assert_eq!(view.header.section_count, written.section_count);
    assert_eq!(view.sections.len(), 12);
    println!(
        "wrote {} ({} sections, N={}, file_size={})",
        out.display(),
        view.sections.len(),
        written.record_count,
        written.file_size
    );
    let _ = Path::new(&out);
    Ok(())
}
