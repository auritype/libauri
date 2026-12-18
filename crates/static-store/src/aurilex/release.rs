//! One release manifest plus its segment.
//!
//! Layout under `root`:
//!
//! ```text
//! manifest.json
//! segments/base-<N>.alx
//! ```
//!
//! `manifest.json` is the release record (path, size, SHA-256, identity).
//! Publishing replaces that file and the segment it names. There is no
//! generation pointer and no rollback switch.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use memmap2::Mmap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::header::FileHeaderV1;
use super::inspect::size_report;
use super::reader::validate_bytes;

pub const MANIFEST_SCHEMA: &str = "auri.v8.release/1";
pub const MANIFEST_FILE: &str = "manifest.json";

/// Reproducible-build timestamp for `manifest.json`: honor `SOURCE_DATE_EPOCH`
/// (https://reproducible-builds.org/specs/source-date-epoch/) when set to a
/// valid non-negative integer, otherwise fall back to the current system time.
/// Segment bytes are content-derived either way; this only pins the manifest
/// record so a regeneration can byte-match a published release.
fn resolve_created_unix() -> u64 {
    resolve_created_unix_from(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())
}

fn resolve_created_unix_from(epoch: Option<&str>) -> u64 {
    epoch
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
}

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("io {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("segment rejected by reader: {0}")]
    Reader(String),
    #[error("size mismatch for {path}: manifest {want} B, file {got} B")]
    Size { path: PathBuf, want: u64, got: u64 },
    #[error("sha256 mismatch for {path}")]
    Sha256 { path: PathBuf },
    #[error("header field {field} of {path} disagrees with manifest")]
    HeaderMismatch { path: PathBuf, field: &'static str },
    #[error("no manifest.json under {0}")]
    NoManifest(PathBuf),
    #[error("manifest {path}: {msg}")]
    Manifest { path: PathBuf, msg: String },
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ReleaseError + '_ {
    move |source| ReleaseError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRecord {
    pub role: String,
    /// Relative to the release root.
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub segment_uuid: String,
    pub dataset_uuid: String,
    pub codec_uuid: String,
    pub codec_schema: u32,
    pub normalization_id: u32,
    pub order_policy_id: u32,
    pub comparator_id: u32,
    pub header_generation: u64,
    pub record_count: u64,
    pub index_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: String,
    pub generation: u64,
    pub previous_generation: Option<u64>,
    pub created_unix: u64,
    pub segments: Vec<SegmentRecord>,
    /// Gate name → "PASS" / "EXPLAIN: …" (non-blocking overage) / "FAIL: …" (M7 gate runner).
    #[serde(default)]
    pub gates: BTreeMap<String, String>,
}

impl ReleaseManifest {
    pub fn all_gates_pass(&self) -> bool {
        !self.gates.is_empty() && self.gates.values().all(|v| !v.starts_with("FAIL"))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_file(path: &Path) -> Result<String, ReleaseError> {
    let mut f = File::open(path).map_err(io_err(path))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(io_err(path))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn fsync_path(path: &Path) -> Result<(), ReleaseError> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io_err(path))
}

/// Write `bytes` to `dst` via `dst.tmp` + fsync + rename + fsync(parent).
fn atomic_write(dst: &Path, bytes: &[u8]) -> Result<(), ReleaseError> {
    let tmp = dst.with_extension("tmp");
    {
        let mut f = File::create(&tmp).map_err(io_err(&tmp))?;
        f.write_all(bytes).map_err(io_err(&tmp))?;
        f.sync_all().map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, dst).map_err(io_err(dst))?;
    if let Some(parent) = dst.parent() {
        fsync_path(parent)?;
    }
    Ok(())
}

fn read_header(path: &Path) -> Result<(FileHeaderV1, u64, u64), ReleaseError> {
    let file = File::open(path).map_err(io_err(path))?;
    // SAFETY: read-only mapping of a file we do not mutate while mapped.
    let map = unsafe { Mmap::map(&file) }.map_err(io_err(path))?;
    let (header, sections) =
        validate_bytes(&map).map_err(|e| ReleaseError::Reader(e.to_string()))?;
    let index = size_report(&header, &sections).index_size_bytes;
    Ok((header, map.len() as u64, index))
}

pub fn manifest_path(root: &Path) -> PathBuf {
    root.join(MANIFEST_FILE)
}

pub fn read_manifest(path: &Path) -> Result<ReleaseManifest, ReleaseError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    let m: ReleaseManifest =
        serde_json::from_slice(&bytes).map_err(|e| ReleaseError::Manifest {
            path: path.to_path_buf(),
            msg: e.to_string(),
        })?;
    if m.schema != MANIFEST_SCHEMA {
        return Err(ReleaseError::Manifest {
            path: path.to_path_buf(),
            msg: format!("schema {} != {MANIFEST_SCHEMA}", m.schema),
        });
    }
    Ok(m)
}

pub fn read_release(root: &Path) -> Result<ReleaseManifest, ReleaseError> {
    let path = manifest_path(root);
    if !path.is_file() {
        return Err(ReleaseError::NoManifest(root.into()));
    }
    read_manifest(&path)
}

/// Independent verification of every segment a manifest names (size, SHA-256, reader, header).
pub fn verify_manifest(root: &Path, m: &ReleaseManifest) -> Result<(), ReleaseError> {
    for seg in &m.segments {
        let path = root.join(&seg.path);
        let (header, size, _) = read_header(&path)?;
        if size != seg.size {
            return Err(ReleaseError::Size {
                path,
                want: seg.size,
                got: size,
            });
        }
        if sha256_file(&path)? != seg.sha256 {
            return Err(ReleaseError::Sha256 { path });
        }
        let checks: [(&'static str, bool); 6] = [
            (
                "segment_uuid",
                hex(&header.segment_uuid) == seg.segment_uuid,
            ),
            ("codec_uuid", hex(&header.codec_uuid) == seg.codec_uuid),
            ("codec_schema", header.codec_schema == seg.codec_schema),
            (
                "normalization_id",
                header.normalization_id == seg.normalization_id,
            ),
            (
                "order_policy_id",
                header.order_policy_id == seg.order_policy_id,
            ),
            ("record_count", header.record_count == seg.record_count),
        ];
        if let Some((field, _)) = checks.iter().find(|(_, ok)| !ok) {
            return Err(ReleaseError::HeaderMismatch { path, field });
        }
    }
    Ok(())
}

/// Runtime open path: the `base` segment `manifest.json` names, after size + header-identity
/// checks. The full SHA-256 stays in [`verify_release`] (publish / CI / doctor).
pub fn resolve_release(root: &Path) -> Result<(ReleaseManifest, PathBuf), ReleaseError> {
    let mpath = manifest_path(root);
    let m = read_release(root)?;
    let seg = m
        .segments
        .iter()
        .find(|s| s.role == "base")
        .ok_or_else(|| ReleaseError::Manifest {
            path: mpath.clone(),
            msg: "no base segment".into(),
        })?;
    let path = root.join(&seg.path);
    let (header, size, _) = read_header(&path)?;
    if size != seg.size {
        return Err(ReleaseError::Size {
            path,
            want: seg.size,
            got: size,
        });
    }
    if hex(&header.segment_uuid) != seg.segment_uuid || header.record_count != seg.record_count {
        return Err(ReleaseError::HeaderMismatch {
            path,
            field: "segment_uuid",
        });
    }
    Ok((m, path))
}

/// Verify `manifest.json` and every segment it names.
pub fn verify_release(root: &Path) -> Result<ReleaseManifest, ReleaseError> {
    let m = read_release(root)?;
    verify_manifest(root, &m)?;
    Ok(m)
}

/// Replace the one release under `root` with `segment_src`.
///
/// The segment is written to `segments/base-<generation>.alx`. `manifest.json` is
/// replaced last. A previous segment with a different path is removed after that.
pub fn publish(
    root: &Path,
    segment_src: &Path,
    generation: u64,
    gates: BTreeMap<String, String>,
) -> Result<ReleaseManifest, ReleaseError> {
    let (header, size, index_size_bytes) = read_header(segment_src)?;
    if size < header.file_size {
        return Err(ReleaseError::Size {
            path: segment_src.into(),
            want: header.file_size,
            got: size,
        });
    }
    let src_sha = sha256_file(segment_src)?;

    let seg_dir = root.join("segments");
    fs::create_dir_all(&seg_dir).map_err(io_err(&seg_dir))?;

    let rel = format!("segments/base-{generation}.alx");
    let dst = root.join(&rel);
    let tmp = dst.with_extension("alx.tmp");
    fs::copy(segment_src, &tmp).map_err(io_err(&tmp))?;
    OpenOptions::new()
        .write(true)
        .open(&tmp)
        .and_then(|f| f.sync_all())
        .map_err(io_err(&tmp))?;
    if sha256_file(&tmp)? != src_sha {
        let _ = fs::remove_file(&tmp);
        return Err(ReleaseError::Sha256 { path: tmp });
    }

    let previous_path = read_release(root).ok().and_then(|m| {
        m.segments
            .iter()
            .find(|s| s.role == "base")
            .map(|s| s.path.clone())
    });

    fs::rename(&tmp, &dst).map_err(io_err(&dst))?;
    fsync_path(&seg_dir)?;

    let manifest = ReleaseManifest {
        schema: MANIFEST_SCHEMA.into(),
        generation,
        previous_generation: None,
        created_unix: resolve_created_unix(),
        segments: vec![SegmentRecord {
            role: "base".into(),
            path: rel.clone(),
            size,
            sha256: src_sha,
            segment_uuid: hex(&header.segment_uuid),
            dataset_uuid: hex(&header.dataset_uuid),
            codec_uuid: hex(&header.codec_uuid),
            codec_schema: header.codec_schema,
            normalization_id: header.normalization_id,
            order_policy_id: header.order_policy_id,
            comparator_id: header.comparator_id,
            header_generation: header.generation,
            record_count: header.record_count,
            index_size_bytes,
        }],
        gates,
    };
    verify_manifest(root, &manifest)?;

    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| ReleaseError::Manifest {
        path: manifest_path(root),
        msg: e.to_string(),
    })?;
    atomic_write(&manifest_path(root), &json)?;

    if let Some(old) = previous_path {
        if old != rel {
            let old_path = root.join(old);
            if old_path.is_file() {
                let _ = fs::remove_file(old_path);
            }
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aurilex::section::{
        encode_directory, SectionEntryV1, SEC_BLOCK_CHECKSUM, SEC_CODE_DICT_L0, SEC_FOOTER,
    };
    use crate::aurilex::writer::{write_segment, FixturePayloads, WriteOptions};
    use tempfile::tempdir;

    #[test]
    fn source_date_epoch_pins_created_unix() {
        assert_eq!(resolve_created_unix_from(Some("1795660817")), 1795660817);
        assert_eq!(resolve_created_unix_from(Some(" 42 ")), 42);
        // Invalid/absent values fall back to system time (non-zero, sane).
        for bad in [None, Some(""), Some("not-a-number"), Some("-1")] {
            assert!(resolve_created_unix_from(bad) > 0, "bad={bad:?}");
        }
    }

    fn tiny_segment(path: &Path, uuid_byte: u8) {
        let entries = vec![
            SectionEntryV1 {
                section_type: SEC_CODE_DICT_L0,
                section_version: 1,
                encoding: 14,
                offset: 8192,
                length: 16,
                item_count: 4,
                item_stride: 4,
                checksum_index: 0,
            },
            SectionEntryV1 {
                section_type: SEC_BLOCK_CHECKSUM,
                section_version: 1,
                encoding: 9,
                offset: 12288,
                length: 12,
                item_count: 3,
                item_stride: 4,
                checksum_index: 0,
            },
            SectionEntryV1 {
                section_type: SEC_FOOTER,
                section_version: 1,
                encoding: 0,
                offset: 16384,
                length: 4096,
                item_count: 1,
                item_stride: 4096,
                checksum_index: 0,
            },
        ];
        let mut payloads = FixturePayloads::default();
        payloads.insert(SEC_CODE_DICT_L0, vec![uuid_byte; 16]);
        let mut header = FileHeaderV1::default();
        header.segment_uuid = [uuid_byte; 16];
        header.record_count = 4;
        header.code_count = 4;
        write_segment(
            path,
            &encode_directory(&entries),
            &payloads,
            WriteOptions {
                header,
                fill_checksum: true,
                fill_footer: true,
            },
        )
        .unwrap();
    }

    #[test]
    fn publish_replaces_the_one_manifest() {
        let work = tempdir().unwrap();
        let root = work.path().join("lexicons");
        let a = work.path().join("a.alx");
        let b = work.path().join("b.alx");
        tiny_segment(&a, 0xA1);
        tiny_segment(&b, 0xB2);

        let m1 = publish(&root, &a, 1, BTreeMap::new()).unwrap();
        assert_eq!(m1.previous_generation, None);
        assert_eq!(m1.segments[0].path, "segments/base-1.alx");
        assert!(manifest_path(&root).is_file());

        let m2 = publish(&root, &b, 1, BTreeMap::new()).unwrap();
        assert_eq!(
            verify_release(&root).unwrap().segments[0].segment_uuid,
            hex(&[0xB2; 16])
        );
        assert_eq!(m2.generation, 1);
        assert!(root.join("segments/base-1.alx").is_file());
    }

    #[test]
    fn republish_drops_the_previous_segment_file() {
        let work = tempdir().unwrap();
        let root = work.path().join("lexicons");
        let a = work.path().join("a.alx");
        let b = work.path().join("b.alx");
        tiny_segment(&a, 1);
        tiny_segment(&b, 2);
        publish(&root, &a, 1, BTreeMap::new()).unwrap();
        publish(&root, &b, 2, BTreeMap::new()).unwrap();
        assert!(!root.join("segments/base-1.alx").exists());
        assert!(root.join("segments/base-2.alx").is_file());
        assert_eq!(verify_release(&root).unwrap().generation, 2);
    }

    #[test]
    fn corrupt_segment_fails_verify() {
        let work = tempdir().unwrap();
        let root = work.path().join("lexicons");
        let a = work.path().join("a.alx");
        tiny_segment(&a, 1);
        publish(&root, &a, 1, BTreeMap::new()).unwrap();
        let p = root.join("segments/base-1.alx");
        let mut bytes = fs::read(&p).unwrap();
        bytes[8192] ^= 0xFF;
        fs::write(&p, bytes).unwrap();
        assert!(matches!(
            verify_release(&root),
            Err(ReleaseError::Sha256 { .. })
        ));
    }

    #[test]
    fn rejects_non_aurilex_source() {
        let work = tempdir().unwrap();
        let root = work.path().join("lexicons");
        let junk = work.path().join("junk.alx");
        fs::write(&junk, vec![0u8; 8192]).unwrap();
        assert!(matches!(
            publish(&root, &junk, 1, BTreeMap::new()),
            Err(ReleaseError::Reader(_))
        ));
    }
}
