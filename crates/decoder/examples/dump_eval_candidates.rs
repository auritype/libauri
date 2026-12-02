//! Record genuine `DecodeEngine` candidate lists (with `answers_key` and `trusted_dictionary_hit`
//! admission facts) for a `.tsv` evaluation set (`id\tinput\tgold\tsyllables\ttags`).
//!
//! Usage:
//!   AURI_LEXICON_ROOT=data/lexicons cargo run --quiet --release -p auri-decoder \
//!     --example dump_eval_candidates -- --tsv eval/sentences-v1.tsv --out sentences-v1.jsonl [--limit 16]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use kernel::foundation::candidate::{CandidateSource, MatchQuality};
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

struct Cli {
    tsv: PathBuf,
    out: PathBuf,
    limit: usize,
}

fn parse_cli() -> Result<Cli, String> {
    let mut tsv: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut limit: usize = 16;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tsv" => tsv = Some(PathBuf::from(args.next().ok_or("--tsv requires path")?)),
            "--out" => out = Some(PathBuf::from(args.next().ok_or("--out requires path")?)),
            "--limit" => {
                let raw = args.next().ok_or("--limit requires integer")?;
                limit = raw.parse().map_err(|_| format!("invalid --limit: {raw}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Cli {
        tsv: tsv.ok_or("usage: dump_eval_candidates --tsv <in.tsv> --out <out.jsonl> [--limit 16]")?,
        out: out.ok_or("usage: dump_eval_candidates --tsv <in.tsv> --out <out.jsonl> [--limit 16]")?,
        limit: limit.max(2),
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn source_code(src: CandidateSource) -> u8 {
    match src {
        CandidateSource::UserDict => 1,
        CandidateSource::Viterbi => 8,
        CandidateSource::Correction => 9,
        CandidateSource::Jianpin => 9,
        _ => 9,
    }
}

fn main() {
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let dict_dir = resolve_pinyin_dict_path().unwrap_or_else(|| {
        eprintln!("error: cannot resolve pinyin lexicon (set AURI_LEXICON_ROOT)");
        std::process::exit(2);
    });

    let engine = DecodeEngine::new();
    engine
        .load_dict(dict_dir.to_str().expect("utf8 dict path"))
        .expect("failed to load pinyin dict");

    let text = fs::read_to_string(&cli.tsv).unwrap_or_else(|e| {
        eprintln!("error reading {}: {e}", cli.tsv.display());
        std::process::exit(1);
    });

    if let Some(parent) = cli.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
    }
    let file = File::create(&cli.out).expect("create output file");
    let mut writer = BufWriter::new(file);
    let config = CoreConfig::default();

    let mut total = 0usize;
    let mut header_seen = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if !header_seen {
            header_seen = true;
            if cols.first().copied() == Some("id") {
                continue;
            }
        }
        if cols.len() < 3 {
            continue;
        }
        let id = cols[0];
        let input = cols[1];
        let gold = cols[2];

        let raw_len: usize = input
            .chars()
            .filter(|c| *c != '\'')
            .map(char::len_utf8)
            .sum();
        let seg = SegmentedPinyin {
            preedit: input.into(),
            quanpin: vec![input.into()],
            jianpin: false,
        };
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            seg,
            CorrectionPolicy::default(),
            cli.limit as u32,
            ConfigEpoch(0),
            0,
        );
        let cands = engine.decode(&req, &config, &[]);
        let width = cands
            .first()
            .map(|c| c.text.chars().count())
            .unwrap_or(0);

        write!(
            writer,
            "{{\"id\":{},\"input\":{},\"gold\":{},\"context\":\"\",\"candidates\":[",
            json_escape(id),
            json_escape(input),
            json_escape(gold)
        )
        .unwrap();

        for (idx, entry) in cands.iter().take(cli.limit).enumerate() {
            if idx > 0 {
                writer.write_all(b",").unwrap();
            }
            let answers_key = entry.consumed_end == raw_len
                || (entry.consumed_end == 0 && entry.text.chars().count() == width);
            let trusted_dictionary_hit = answers_key
                && entry.word_count <= 1
                && entry.match_quality == MatchQuality::Exact
                && matches!(
                    entry.source,
                    CandidateSource::UserDict | CandidateSource::Viterbi
                )
                && !entry.text.chars().any(|c| c.is_ascii_alphabetic());
            write!(
                writer,
                "{{\"text\":{},\"source\":{},\"answers_key\":{},\"trusted_dictionary_hit\":{}}}",
                json_escape(&entry.text),
                source_code(entry.source),
                answers_key,
                trusted_dictionary_hit,
            )
            .unwrap();
        }
        writer.write_all(b"]}\n").unwrap();
        total += 1;
    }
    writer.flush().unwrap();
    eprintln!(
        "dumped {total} cases from {} to {} (dict={})",
        cli.tsv.display(),
        cli.out.display(),
        dict_dir.display()
    );
}
