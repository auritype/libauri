//! Audit table (Wubi86/98) releases: manifest verify, code order, empty
//! readings/units, and no PUA/Kangxi-radical text.
//!
//! ```text
//! cargo run --release -p auri-lexical --example audit_table -- <root> [<root>...]
//! ```
//!
//! `<root>` is a release directory (`manifest.json` + `segments/`), e.g.
//! `runtime/data/lexicons/wubi86`. Prints `AUDIT OK` per root.

use std::path::PathBuf;
use std::process::ExitCode;

use auri_lexical::V8Lexicon;
use auri_static_store::aurilex::release::verify_release;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("AUDIT FAILED: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let roots: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    if roots.is_empty() {
        return Err("usage: audit_table <release_root> [<release_root>...]".into());
    }
    for root in roots {
        audit(&root)?;
    }
    Ok(())
}

fn audit(root: &PathBuf) -> Result<(), String> {
    let manifest = verify_release(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let lex = V8Lexicon::open(root).map_err(|e| e.to_string())?;
    let n = lex.entry_count();
    if n as u64 != manifest.segments[0].record_count {
        return Err(format!(
            "{}: record_count {} != manifest {}",
            root.display(),
            n,
            manifest.segments[0].record_count
        ));
    }
    let mut prev = String::new();
    let mut single = 0usize;
    let mut multi = 0usize;
    for i in 0..n as u32 {
        let c = lex
            .candidate(i)
            .ok_or_else(|| format!("{} row {i}: unreadable", root.display()))?;
        if c.pinyin.is_empty()
            || c.pinyin.len() > 4
            || !c.pinyin.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Err(format!(
                "{} row {i}: bad code {:?}",
                root.display(),
                c.pinyin
            ));
        }
        if c.pinyin < prev {
            return Err(format!(
                "{} row {i}: code {:?} sorts before {:?}",
                root.display(),
                c.pinyin,
                prev
            ));
        }
        if !c.units.is_empty() || !c.alt.is_empty() {
            return Err(format!(
                "{} row {i} {}/{}: table row has reading/units",
                root.display(),
                c.pinyin,
                c.text
            ));
        }
        if c.text.is_empty()
            || c.text.chars().any(is_pua)
            || c.text.chars().any(is_excluded_radical)
        {
            return Err(format!("{} row {i} {}: bad text", root.display(), c.pinyin));
        }
        if c.text.chars().count() == 1 {
            single += 1;
        } else {
            multi += 1;
        }
        prev = c.pinyin;
    }
    println!(
        "{}: generation={} entries={n} single={single} multi={multi} sha256={} AUDIT OK",
        root.display(),
        manifest.generation,
        &manifest.segments[0].sha256[..16.min(manifest.segments[0].sha256.len())]
    );
    Ok(())
}

fn is_pua(ch: char) -> bool {
    let cp = ch as u32;
    (0xE000..=0xF8FF).contains(&cp) || (0xF0000..=0x10FFFF).contains(&cp)
}

fn is_excluded_radical(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x2EFF).contains(&cp)
        || (0x2F00..=0x2FDF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x2F800..=0x2FA1F).contains(&cp)
}
