use std::fs;
use std::path::PathBuf;

use auri_symbol_format::{
    encode_catalog, SymbolSourceEntry, CAT_ARROW, CAT_BOX, CAT_BRAILLE, CAT_EMOJI, CAT_FULLWIDTH,
    CAT_GREEK, CAT_HALFWIDTH, CAT_IPA, CAT_KAOMOJI, CAT_MATH, CAT_ORDINAL, CAT_OTHER, CAT_PINYIN,
    CAT_SCRIPT, CAT_SUPERSUB, CAT_UNIT,
};
use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::Deserialize;

#[derive(Parser, Debug)]
#[command(name = "auri-symbol-pack")]
struct Args {
    /// Input symbols.toml
    #[arg(long)]
    input: PathBuf,
    /// Output symbol.bin
    #[arg(long)]
    output: PathBuf,
}

#[derive(Debug, Deserialize)]
struct File {
    #[serde(default)]
    symbol: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    key: String,
    category: String,
    surface: String,
    #[serde(default)]
    sort_order: u32,
}

fn category_id(name: &str) -> Result<u16> {
    Ok(match name {
        "emoji" => CAT_EMOJI,
        "kaomoji" => CAT_KAOMOJI,
        "math" => CAT_MATH,
        "greek" => CAT_GREEK,
        "supersub" => CAT_SUPERSUB,
        "other" | "special" => CAT_OTHER,
        "arrow" => CAT_ARROW,
        "box" => CAT_BOX,
        "ordinal" => CAT_ORDINAL,
        "ipa" => CAT_IPA,
        "braille" => CAT_BRAILLE,
        "fullwidth" => CAT_FULLWIDTH,
        "halfwidth" => CAT_HALFWIDTH,
        "unit" => CAT_UNIT,
        "pinyin" => CAT_PINYIN,
        "script" => CAT_SCRIPT,
        other => bail!("unknown category {other}"),
    })
}

fn main() -> Result<()> {
    let args = Args::parse();
    let text = fs::read_to_string(&args.input)
        .with_context(|| format!("read {}", args.input.display()))?;
    let file: File = toml::from_str(&text).context("parse symbols.toml")?;
    let owned: Vec<(String, u16, String, u32)> = file
        .symbol
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            let cat = category_id(&e.category)?;
            let order = if e.sort_order == 0 {
                (i as u32) + 1
            } else {
                e.sort_order
            };
            Ok((e.key, cat, e.surface, order))
        })
        .collect::<Result<_>>()?;
    let entries: Vec<SymbolSourceEntry<'_>> = owned
        .iter()
        .map(|(k, c, s, o)| SymbolSourceEntry {
            key: k,
            category: *c,
            surface: s,
            sort_order: *o,
        })
        .collect();
    let bytes = encode_catalog(&entries).context("encode")?;
    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, bytes).with_context(|| format!("write {}", args.output.display()))?;
    println!(
        "wrote {} entries to {}",
        entries.len(),
        args.output.display()
    );
    Ok(())
}
