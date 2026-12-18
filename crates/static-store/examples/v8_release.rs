//! M7 release CLI: Index Size inspection, Release Manifest publish / verify / rollback.
//!
//! ```text
//! cargo run -p auri-static-store --example v8_release -- inspect  --segment S.alx [--json]
//! cargo run -p auri-static-store --example v8_release -- publish  --root R --segment S.alx --generation N [--gates gates.json]
//! cargo run -p auri-static-store --example v8_release -- verify   --root R
//! cargo run -p auri-static-store --example v8_release -- status   --root R
//! ```

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use auri_static_store::aurilex::inspect::size_report;
use auri_static_store::aurilex::open_mapped;
use auri_static_store::aurilex::release::{publish, verify_release};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Args {
    root: Option<PathBuf>,
    segment: Option<PathBuf>,
    generation: Option<u64>,
    gates: Option<PathBuf>,
    json: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{k} needs a value"));
        match k.as_str() {
            "--root" => a.root = Some(val()?.into()),
            "--segment" => a.segment = Some(val()?.into()),
            "--generation" => a.generation = Some(val()?.parse().map_err(|e| format!("{e}"))?),
            "--gates" => a.gates = Some(val()?.into()),
            "--json" => a.json = true,
            other => return Err(format!("unknown arg {other}")),
        }
    }
    Ok(a)
}

fn run() -> Result<(), String> {
    let mut it = env::args().skip(1);
    let cmd = it
        .next()
        .ok_or("subcommand: inspect|publish|verify|status")?;
    let a = parse(it)?;
    let root = || a.root.clone().ok_or("--root required");
    match cmd.as_str() {
        "inspect" => {
            let seg = a.segment.clone().ok_or("--segment required")?;
            let view = open_mapped(&seg).map_err(|e| e.to_string())?;
            let r = size_report(&view.header, &view.sections);
            if a.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "{:<22} {:>7} {:>12} {:>8}  class",
                    "section", "type", "bytes", "pages"
                );
                for s in &r.sections {
                    println!(
                        "{:<22} 0x{:04x} {:>12} {:>8}  {:?}",
                        s.name, s.section_type, s.length, s.pages_4k, s.class
                    );
                }
                let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
                println!(
                    "file_size            {:>12} ({:.2} MiB)",
                    r.file_size,
                    mib(r.file_size)
                );
                println!(
                    "index_size (R1)      {:>12} ({:.2} MiB) = core {} + hot {}",
                    r.index_size_bytes,
                    mib(r.index_size_bytes),
                    r.index_core_bytes,
                    r.hot_first_screen_bytes
                );
                println!(
                    "payload              {:>12} ({:.2} MiB)",
                    r.payload_bytes,
                    mib(r.payload_bytes)
                );
                println!("integrity            {:>12}", r.integrity_bytes);
                println!("header+directory     {:>12}", r.header_directory_bytes);
                println!("padding              {:>12}", r.padding_bytes);
                println!("index/payload ratio  {:>12.3}", r.index_data_ratio);
            }
        }
        "publish" => {
            let seg = a.segment.clone().ok_or("--segment required")?;
            let gen = a.generation.ok_or("--generation required")?;
            let gates: BTreeMap<String, String> = match &a.gates {
                Some(p) => serde_json::from_slice(&fs::read(p).map_err(|e| e.to_string())?)
                    .map_err(|e| format!("gates json: {e}"))?,
                None => BTreeMap::new(),
            };
            let m = publish(&root()?, &seg, gen, gates).map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?
            );
        }
        "verify" => {
            let m = verify_release(&root()?).map_err(|e| e.to_string())?;
            println!(
                "OK generation={} segments={} gates_pass={}",
                m.generation,
                m.segments.len(),
                m.all_gates_pass()
            );
        }
        "status" => {
            let m = verify_release(&root()?).map_err(|e| e.to_string())?;
            let path = m.segments.first().map(|s| s.path.as_str()).unwrap_or("-");
            println!(
                "manifest={} segment={path}",
                auri_static_store::aurilex::release::MANIFEST_FILE
            );
        }
        other => return Err(format!("unknown subcommand {other}")),
    }
    Ok(())
}
