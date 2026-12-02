//! Build `runtime/data/emoji/emoji.bin` from the product-owned TOML source.
//!
//! This tool is intentionally outside the runtime library: the library only
//! reads the generated catalog. The writer and reader share
//! `auri-emoji-format` so the binary layout cannot drift.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use auri_emoji_format::{
    encode_catalog, EmojiSourceEntry, MAX_DESCRIPTION_BYTES, MAX_EMOJI_BYTES, MAX_KEYWORD_BYTES,
};
use clap::Parser;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Parser)]
#[command(
    name = "auri-emoji-pack",
    about = "Compile emoji.toml into the compact AuriType emoji catalog"
)]
struct Cli {
    /// Maintained TOML dictionary.
    #[arg(long)]
    input: PathBuf,

    /// Output `.bin` (or existing file to check with --check).
    #[arg(long)]
    output: PathBuf,

    /// Re-generate in memory and compare with --output; do not write.
    #[arg(long)]
    check: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmojiFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    emoji: Vec<EmojiRecord>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmojiRecord {
    emoji: String,
    description: String,
    #[serde(default)]
    keywords: Vec<String>,
}

struct OwnedEntry {
    emoji: String,
    description: String,
    keywords: Vec<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("auri-emoji-pack: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let raw =
        fs::read_to_string(&cli.input).with_context(|| format!("read {}", cli.input.display()))?;
    let file: EmojiFile =
        toml::from_str(&raw).with_context(|| format!("parse {}", cli.input.display()))?;
    if file.schema_version != 1 {
        bail!(
            "unsupported schema_version {} (want 1) in {}",
            file.schema_version,
            cli.input.display()
        );
    }

    let entries = normalize(file.emoji);
    if entries.is_empty() {
        bail!("no valid emoji entries in {}", cli.input.display());
    }

    let mut keyword_refs: Vec<Vec<&str>> = Vec::with_capacity(entries.len());
    for entry in &entries {
        keyword_refs.push(entry.keywords.iter().map(String::as_str).collect());
    }
    let source: Vec<EmojiSourceEntry<'_>> = entries
        .iter()
        .zip(keyword_refs.iter())
        .map(|(entry, keywords)| EmojiSourceEntry {
            emoji: &entry.emoji,
            description: &entry.description,
            keywords,
        })
        .collect();

    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let source_hash: [u8; 32] = hasher.finalize().into();
    let bytes = encode_catalog(&source, source_hash)?;
    let keyword_count: usize = source.iter().map(|entry| entry.keywords.len()).sum();
    eprintln!(
        "auri-emoji-pack: {} entries, {} keywords, {} bytes",
        entries.len(),
        keyword_count,
        bytes.len()
    );

    if cli.check {
        let existing = fs::read(&cli.output).with_context(|| {
            format!(
                "read {} for --check; run without --check to generate it",
                cli.output.display()
            )
        })?;
        if existing != bytes {
            eprintln!(
                "auri-emoji-pack: stale catalog: {} (source {}); run `make emoji-catalog`",
                cli.output.display(),
                cli.input.display()
            );
            return Ok(ExitCode::from(3));
        }
        eprintln!("auri-emoji-pack: up to date: {}", cli.output.display());
        return Ok(ExitCode::SUCCESS);
    }

    write_atomic(&cli.output, &bytes)?;
    eprintln!("auri-emoji-pack: wrote {}", cli.output.display());
    Ok(ExitCode::SUCCESS)
}

fn normalize(records: Vec<EmojiRecord>) -> Vec<OwnedEntry> {
    let mut entries: Vec<OwnedEntry> = Vec::new();
    let mut by_emoji: HashMap<String, usize> = HashMap::new();
    for (index, record) in records.into_iter().enumerate() {
        let emoji = record.emoji.trim().to_string();
        let description = record.description.trim().to_string();
        if let Err(reason) = validate_record(&emoji, &description, &record.keywords) {
            eprintln!("auri-emoji-pack: skip record {}: {reason}", index + 1);
            continue;
        }
        let mut keywords: Vec<String> = Vec::new();
        for keyword in record.keywords {
            let keyword = keyword.trim();
            if keyword.is_empty() || keyword.len() > MAX_KEYWORD_BYTES {
                eprintln!(
                    "auri-emoji-pack: skip keyword for '{}': empty or too long",
                    emoji
                );
                continue;
            }
            if !keywords.iter().any(|existing| existing == keyword) {
                keywords.push(keyword.to_string());
            }
        }
        if keywords.is_empty() {
            eprintln!("auri-emoji-pack: skip '{emoji}': no valid keywords");
            continue;
        }
        if let Some(&existing) = by_emoji.get(&emoji) {
            let target = &mut entries[existing];
            for keyword in keywords {
                if !target.keywords.iter().any(|existing| existing == &keyword) {
                    target.keywords.push(keyword);
                }
            }
            continue;
        }
        by_emoji.insert(emoji.clone(), entries.len());
        entries.push(OwnedEntry {
            emoji,
            description,
            keywords,
        });
    }
    entries
}

fn validate_record(emoji: &str, description: &str, keywords: &[String]) -> Result<(), String> {
    if emoji.is_empty() {
        return Err("empty emoji".into());
    }
    if emoji.len() > MAX_EMOJI_BYTES {
        return Err(format!(
            "emoji too long: {} bytes (max {MAX_EMOJI_BYTES})",
            emoji.len()
        ));
    }
    if description.is_empty() {
        return Err("empty description".into());
    }
    if description.len() > MAX_DESCRIPTION_BYTES {
        return Err(format!(
            "description too long: {} bytes (max {MAX_DESCRIPTION_BYTES})",
            description.len()
        ));
    }
    if keywords.is_empty() {
        return Err("no keywords".into());
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
    }
    let tmp = path.with_extension("bin.tmp");
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(emoji: &str, description: &str, keywords: &[&str]) -> EmojiRecord {
        EmojiRecord {
            emoji: emoji.into(),
            description: description.into(),
            keywords: keywords.iter().map(|s| (*s).into()).collect(),
        }
    }

    #[test]
    fn committed_example_source_parses() {
        let file: EmojiFile =
            toml::from_str(include_str!("../examples/emoji.toml")).expect("example TOML");
        assert_eq!(file.schema_version, 1);
        let entries = normalize(file.emoji);
        assert_eq!(entries.len(), 2);
        let keywords: Vec<Vec<&str>> = entries
            .iter()
            .map(|entry| entry.keywords.iter().map(String::as_str).collect())
            .collect();
        let source: Vec<EmojiSourceEntry<'_>> = entries
            .iter()
            .zip(keywords.iter())
            .map(|(entry, keywords)| EmojiSourceEntry {
                emoji: &entry.emoji,
                description: &entry.description,
                keywords,
            })
            .collect();
        let catalog =
            auri_emoji_format::EmojiCatalog::from_bytes(encode_catalog(&source, [0; 32]).unwrap())
                .unwrap();
        assert!(catalog.search("笑").iter().any(|m| m.emoji == "😊"));
    }

    #[test]
    fn duplicate_emoji_merges_keywords_and_keeps_order() {
        let entries = normalize(vec![
            record("😊", "微笑", &["笑", "开心", "笑"]),
            record("⭐", "星星", &["星星"]),
            record("😊", "ignored", &["哈哈", "开心"]),
        ]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].emoji, "😊");
        assert_eq!(entries[0].keywords, vec!["笑", "开心", "哈哈"]);
        assert_eq!(entries[1].emoji, "⭐");
    }

    #[test]
    fn generated_catalog_is_loadable_and_deterministic() {
        let entries = normalize(vec![record("😊", "微笑", &["笑", "开心"])]);
        let keywords: Vec<Vec<&str>> = entries
            .iter()
            .map(|entry| entry.keywords.iter().map(String::as_str).collect())
            .collect();
        let source: Vec<EmojiSourceEntry<'_>> = entries
            .iter()
            .zip(keywords.iter())
            .map(|(entry, keywords)| EmojiSourceEntry {
                emoji: &entry.emoji,
                description: &entry.description,
                keywords,
            })
            .collect();
        let first = encode_catalog(&source, [1u8; 32]).unwrap();
        let second = encode_catalog(&source, [1u8; 32]).unwrap();
        assert_eq!(first, second);
        let catalog = auri_emoji_format::EmojiCatalog::from_bytes(first).unwrap();
        assert!(catalog.search("微笑").iter().any(|m| m.emoji == "😊"));
    }

    #[test]
    fn invalid_records_are_skipped() {
        let entries = normalize(vec![
            record("", "bad", &["x"]),
            record("😊", "", &["笑"]),
            record("😊", "微笑", &[]),
            record("😢", "哭泣", &["哭"]),
        ]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].emoji, "😢");
    }
}
