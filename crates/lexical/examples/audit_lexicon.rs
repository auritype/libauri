//! Lexicon release audit: release verification (size + SHA-256 + header identity), then a full
//! row scan of the AURILEX segment checking code order and reading invariants.
//!
//! Also enforces Atomic enum gate A: every exact block length ≤ `SINGLE_SYLLABLE_ENUM_LIMIT`,
//! and ENUM ≤ verified `exact_block_top` workset (`EXACT_DIRECT_MAX_ROWS` today).
//! Gate fields bind to the manifest segment sha256 / generation (publish artifact).
//!
//! ```text
//! cargo run --release -p auri-lexical --example audit_lexicon -- [<lexicon_root>]
//! ```
//! `<lexicon_root>` defaults to `AURI_LEXICON_ROOT`; the release is `<lexicon_root>/pinyin`.
//! Prints `AUDIT OK` on success, exits non-zero otherwise.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use auri_lexical::{V8Lexicon, EXACT_DIRECT_MAX_ROWS, SINGLE_SYLLABLE_ENUM_LIMIT};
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
    let root = std::env::args()
        .nth(1)
        .or_else(|| {
            std::env::var("AURI_LEXICON_ROOT")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .map(PathBuf::from)
        .ok_or("usage: audit_lexicon <lexicon_root>  (or set AURI_LEXICON_ROOT)")?;
    let release = root.join("pinyin");
    let manifest = verify_release(&release).map_err(|e| format!("{}: {e}", release.display()))?;
    let lex = V8Lexicon::open(&release).map_err(|e| e.to_string())?;
    let n = lex.entry_count();
    if n as u64 != manifest.segments[0].record_count {
        return Err(format!(
            "record_count {} != manifest {}",
            n, manifest.segments[0].record_count
        ));
    }

    let (mut units_total, mut units_toned, mut with_units, mut alt_rows, mut alt_readings) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut prev = String::new();
    let mut block_start = 0u32;
    let mut max_atomic_block_len = 0usize;
    let mut max_atomic_block_key = String::new();
    let mut overflow_block_count = 0usize;
    let mut single_char_in_max = 0usize;
    let mut multi_char_in_max = 0usize;
    for i in 0..n as u32 {
        let c = lex
            .candidate(i)
            .ok_or_else(|| format!("row {i}: unreadable"))?;
        if c.pinyin.is_empty() || !c.pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err(format!("row {i}: bad code {:?}", c.pinyin));
        }
        if c.pinyin < prev {
            return Err(format!(
                "row {i}: code {:?} sorts before {:?}",
                c.pinyin, prev
            ));
        }
        if c.pinyin != prev && i > 0 {
            let block_len = (i - block_start) as usize;
            if block_len > max_atomic_block_len {
                max_atomic_block_len = block_len;
                max_atomic_block_key = prev.clone();
                single_char_in_max = 0;
                multi_char_in_max = 0;
                for j in block_start..i {
                    if let Some(row) = lex.candidate(j) {
                        if row.text.chars().count() == 1 {
                            single_char_in_max += 1;
                        } else {
                            multi_char_in_max += 1;
                        }
                    }
                }
            }
            if block_len > SINGLE_SYLLABLE_ENUM_LIMIT {
                overflow_block_count += 1;
            }
            block_start = i;
        }
        if !c.units.is_empty() {
            with_units += 1;
            let sum: usize = c.units.iter().map(|b| (b & 0x0F) as usize).sum();
            if sum != c.pinyin.len() {
                return Err(format!(
                    "row {i} {}/{}: unit lengths sum {sum}",
                    c.pinyin, c.text
                ));
            }
            units_total += c.units.len();
            units_toned += c.units.iter().filter(|b| (*b >> 4) & 0x07 != 0).count();
        }
        let alt_flag = c.units.first().is_some_and(|b| b & 0x80 != 0);
        if alt_flag != !c.alt.is_empty() {
            return Err(format!(
                "row {i} {}/{}: alt flag / alt bytes disagree",
                c.pinyin, c.text
            ));
        }
        if !c.alt.is_empty() {
            let k = c.alt[0] as usize;
            if k == 0 || c.alt.len() != 1 + k * c.units.len() {
                return Err(format!(
                    "row {i} {}/{}: alt length {}",
                    c.pinyin,
                    c.text,
                    c.alt.len()
                ));
            }
            alt_rows += 1;
            alt_readings += k;
        }
        prev = c.pinyin;
    }
    if n > 0 {
        let block_len = n - block_start as usize;
        if block_len > max_atomic_block_len {
            max_atomic_block_len = block_len;
            max_atomic_block_key = prev.clone();
            single_char_in_max = 0;
            multi_char_in_max = 0;
            for j in block_start..n as u32 {
                if let Some(row) = lex.candidate(j) {
                    if row.text.chars().count() == 1 {
                        single_char_in_max += 1;
                    } else {
                        multi_char_in_max += 1;
                    }
                }
            }
        }
        if block_len > SINGLE_SYLLABLE_ENUM_LIMIT {
            overflow_block_count += 1;
        }
    }

    // Gate: ENUM must not exceed verified full-enumeration algorithm workset.
    if SINGLE_SYLLABLE_ENUM_LIMIT as u32 > EXACT_DIRECT_MAX_ROWS {
        return Err(format!(
            "atomic_enum_limit {SINGLE_SYLLABLE_ENUM_LIMIT} > verified exact_block_top workset {EXACT_DIRECT_MAX_ROWS}"
        ));
    }
    let audit_status = if overflow_block_count == 0 {
        "PASS"
    } else {
        "FAIL"
    };
    let mut gates: BTreeMap<String, String> = BTreeMap::new();
    gates.insert("lexicon_generation".into(), manifest.generation.to_string());
    gates.insert(
        "lexicon_content_hash".into(),
        manifest.segments[0].sha256.clone(),
    );
    gates.insert(
        "max_atomic_block_len".into(),
        max_atomic_block_len.to_string(),
    );
    gates.insert("max_atomic_block_key".into(), max_atomic_block_key.clone());
    gates.insert(
        "atomic_enum_limit".into(),
        SINGLE_SYLLABLE_ENUM_LIMIT.to_string(),
    );
    gates.insert(
        "overflow_block_count".into(),
        overflow_block_count.to_string(),
    );
    gates.insert("audit_status".into(), audit_status.into());
    gates.insert(
        "max_block_single_char".into(),
        single_char_in_max.to_string(),
    );
    gates.insert("max_block_multi_char".into(), multi_char_in_max.to_string());

    let pct = |a: usize, b: usize| {
        if b == 0 {
            0.0
        } else {
            100.0 * a as f64 / b as f64
        }
    };
    println!(
        "generation={} entries={n} segment={:.2}MB index={:.2}MB sha256={}",
        manifest.generation,
        manifest.segments[0].size as f64 / 1_048_576.0,
        manifest.segments[0].index_size_bytes as f64 / 1_048_576.0,
        &manifest.segments[0].sha256[..16.min(manifest.segments[0].sha256.len())]
    );
    println!(
        "readings: rows_with_units={:.2}% tone_coverage={:.2}% ({units_toned}/{units_total}) alt_rows={alt_rows} alt_readings={alt_readings}",
        pct(with_units, n),
        pct(units_toned, units_total)
    );
    println!(
        "atomic_enum_gate: status={audit_status} max_block={max_atomic_block_len} key={max_atomic_block_key:?} enum_limit={SINGLE_SYLLABLE_ENUM_LIMIT} overflow={overflow_block_count} single={single_char_in_max} multi={multi_char_in_max}"
    );
    for (k, v) in &gates {
        println!("gate.{k}={v}");
    }
    if overflow_block_count > 0 {
        return Err(format!(
            "exact_block_len > SINGLE_SYLLABLE_ENUM_LIMIT ({SINGLE_SYLLABLE_ENUM_LIMIT}): overflow_block_count={overflow_block_count} max={max_atomic_block_len} key={max_atomic_block_key}"
        ));
    }
    println!("AUDIT OK");
    Ok(())
}
