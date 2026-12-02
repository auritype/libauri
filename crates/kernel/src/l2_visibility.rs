//! L2 / plane crates must not name `kernel::state` or `kernel::runtime`.
//!
//! Feature unification can make those modules visible when C-ABI is in the
//! same graph. This scan is the backstop: isolated `cargo test -p kernel`
//! fails if a non-assembly crate imports the writer / Session Actor.

use std::fs;
use std::path::{Path, PathBuf};

const KERNEL_FREE_CRATES: &[&str] = &[
    "config",
    "context",
    "lexical",
    "lifecycle",
    "render",
    "cloud-ai",
    "neural",
];

const NON_ASSEMBLY_CRATES: &[&str] = &[
    "input",
    "decoder",
    "ranking",
    "memory",
    "lexical",
    "static-store",
    "render",
    "neural",
    "cloud-ai",
    "lifecycle",
    "capabilities",
];

fn scan_rs(dir: &Path, hits: &mut Vec<String>, forbidden: impl Fn(&str) -> bool + Copy) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("target") {
                continue;
            }
            scan_rs(&path, hits, forbidden);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if forbidden(line) {
                hits.push(format!("{}:{}:{line}", path.display(), i + 1));
            }
        }
    }
}

fn crate_src(crates_root: &Path, name: &str) -> PathBuf {
    crates_root.join(name).join("src")
}

#[test]
fn non_assembly_crates_do_not_import_kernel_state_or_runtime() {
    let crates_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut hits = Vec::new();
    for name in NON_ASSEMBLY_CRATES {
        scan_rs(&crate_src(&crates_root, name), &mut hits, |line| {
            line.contains("kernel::state") || line.contains("kernel::runtime")
        });
    }
    assert!(
        hits.is_empty(),
        "L2/plane crates may use kernel::foundation / kernel::protocol only.\n{}",
        hits.join("\n")
    );
}

#[test]
fn value_planes_do_not_name_kernel() {
    let crates_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut hits = Vec::new();
    for name in KERNEL_FREE_CRATES {
        scan_rs(&crate_src(&crates_root, name), &mut hits, |line| {
            line.contains("kernel::")
        });
    }
    assert!(
        hits.is_empty(),
        "these crates must not name kernel:: (depend on auri-protocol instead).\n{}",
        hits.join("\n")
    );
}
