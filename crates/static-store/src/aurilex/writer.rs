//! Assemble a complete AURILEX file from a Section Directory + payloads.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::crc32c::crc32c;
use super::header::{encode_header, FileHeaderV1, HEADER_BYTES};
use super::section::{
    encode_directory, parse_directory, SectionEntryV1, SectionError, DIR_ENTRY_BYTES, PAGE_ALIGN,
    SEC_BLOCK_CHECKSUM, SEC_FOOTER,
};

#[derive(Debug, Error)]
pub enum WriteError {
    #[error(transparent)]
    Section(#[from] SectionError),
    #[error("missing payload for section 0x{0:04x}")]
    MissingPayload(u32),
    #[error("payload for 0x{ty:04x}: got {got} B, directory says {want} B")]
    PayloadLen { ty: u32, got: usize, want: u64 },
    #[error("section_table length {0} != entries * {DIR_ENTRY_BYTES}")]
    TableLen(usize),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Msg(String),
}

#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    pub header: FileHeaderV1,
    /// When true, compute BLOCK_CHECKSUM over `[0, checksum_offset)` after payloads are placed.
    pub fill_checksum: bool,
    /// When true, write FOOTER body (file_size / directory_offset / section_count / crc).
    pub fill_footer: bool,
}

/// Maps `section_type` → payload bytes (or absolute/relative path resolved by caller).
#[derive(Debug, Default)]
pub struct FixturePayloads {
    pub by_type: BTreeMap<u32, Vec<u8>>,
}

impl FixturePayloads {
    pub fn insert(&mut self, ty: u32, bytes: Vec<u8>) {
        self.by_type.insert(ty, bytes);
    }

    /// Load one payload file for `section_type`. Absolute paths are used as-is;
    /// relative names join `base_dir`.
    pub fn load_file(
        &mut self,
        section_type: u32,
        base_dir: &Path,
        payload: &str,
    ) -> Result<(), WriteError> {
        let path = {
            let p = PathBuf::from(payload);
            if p.is_absolute() {
                p
            } else {
                base_dir.join(p)
            }
        };
        let mut f = File::open(&path)
            .map_err(|e| WriteError::Msg(format!("open {}: {e}", path.display())))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        self.insert(section_type, buf);
        Ok(())
    }
}

/// Content-derived identity (RFC 9562 v8 layout): `(segment_uuid, dataset_uuid)`.
///
/// `dataset_uuid` hashes the lexical content (code column, records, text);
/// `segment_uuid` hashes the directory plus every payload. Rebuilding identical input
/// reproduces both; any content or index change yields a new snapshot identity.
pub fn content_identity(directory: &[u8], payloads: &FixturePayloads) -> ([u8; 16], [u8; 16]) {
    use super::section::{SEC_CODE_DICT, SEC_RECORD_TABLE, SEC_TEXT_POOL};
    use sha2::{Digest, Sha256};
    let finish = |h: Sha256| {
        let d = h.finalize();
        let mut u = [0u8; 16];
        u.copy_from_slice(&d[..16]);
        u[6] = (u[6] & 0x0F) | 0x80;
        u[8] = (u[8] & 0x3F) | 0x80;
        u
    };
    let mut seg = Sha256::new();
    seg.update(b"AURILEX-SEGMENT-V1");
    seg.update(directory);
    for (ty, bytes) in &payloads.by_type {
        seg.update(ty.to_le_bytes());
        seg.update((bytes.len() as u64).to_le_bytes());
        seg.update(bytes);
    }
    let mut data = Sha256::new();
    data.update(b"AURILEX-DATASET-V1");
    for ty in [SEC_CODE_DICT, SEC_RECORD_TABLE, SEC_TEXT_POOL] {
        let bytes = payloads.by_type.get(&ty).map(Vec::as_slice).unwrap_or(&[]);
        data.update(ty.to_le_bytes());
        data.update((bytes.len() as u64).to_le_bytes());
        data.update(bytes);
    }
    (finish(seg), finish(data))
}

fn align_up(n: u64, align: u64) -> u64 {
    (n + align - 1) / align * align
}

/// One payload section to place with [`assemble_segment`].
#[derive(Debug, Clone)]
pub struct PlannedSection {
    pub section_type: u32,
    pub encoding: u16,
    pub item_count: u64,
    pub item_stride: u32,
    /// Place immediately after the previous section instead of on a 4 KiB boundary.
    pub packed: bool,
    pub bytes: Vec<u8>,
}

/// Lay out `sections` in order (4 KiB aligned unless `packed`), append BLOCK_CHECKSUM and
/// FOOTER, derive content identity, and return the finished header plus file image.
///
/// `header.record_count`, `code_count` and `generation` are taken from the caller; layout,
/// identity, `section_count`, `directory_offset` and `file_size` are filled here.
pub fn assemble_segment(
    mut header: FileHeaderV1,
    sections: Vec<PlannedSection>,
) -> Result<(FileHeaderV1, Vec<u8>), WriteError> {
    let page = PAGE_ALIGN as u64;
    let n_entries = sections.len() + 2;
    if HEADER_BYTES as u64 > page || (n_entries * DIR_ENTRY_BYTES) as u64 > page {
        return Err(WriteError::Msg(format!(
            "{n_entries} directory entries exceed one page"
        )));
    }
    let mut cursor = page + (n_entries * DIR_ENTRY_BYTES) as u64;
    let mut entries = Vec::with_capacity(n_entries);
    let mut payloads = FixturePayloads::default();
    for s in sections {
        let offset = if s.packed {
            cursor
        } else {
            align_up(cursor, page)
        };
        entries.push(SectionEntryV1 {
            section_type: s.section_type,
            section_version: 1,
            encoding: s.encoding,
            offset,
            length: s.bytes.len() as u64,
            item_count: s.item_count,
            item_stride: s.item_stride,
            checksum_index: 0,
        });
        cursor = offset + s.bytes.len() as u64;
        if payloads.by_type.insert(s.section_type, s.bytes).is_some() {
            return Err(SectionError::Duplicate(s.section_type).into());
        }
    }
    let cs_off = align_up(cursor, page);
    let blocks = cs_off / page;
    entries.push(SectionEntryV1 {
        section_type: SEC_BLOCK_CHECKSUM,
        section_version: 1,
        encoding: super::section::encoding::CRC32C_BLOCKS,
        offset: cs_off,
        length: blocks * 4,
        item_count: blocks,
        item_stride: 4,
        checksum_index: 0,
    });
    let ft_off = align_up(cs_off + blocks * 4, page);
    let file_size = ft_off + page;
    entries.push(SectionEntryV1 {
        section_type: SEC_FOOTER,
        section_version: 1,
        encoding: super::section::encoding::NONE,
        offset: ft_off,
        length: page,
        item_count: 1,
        item_stride: PAGE_ALIGN as u32,
        checksum_index: 0,
    });

    let directory = encode_directory(&entries);
    let (segment_uuid, dataset_uuid) = content_identity(&directory, &payloads);
    header.segment_uuid = segment_uuid;
    header.dataset_uuid = dataset_uuid;
    header.section_count = entries.len() as u32;
    header.directory_offset = page;
    header.file_size = file_size;

    let mut image = vec![0u8; file_size as usize];
    image[..HEADER_BYTES].copy_from_slice(&encode_header(&header));
    image[PAGE_ALIGN..PAGE_ALIGN + directory.len()].copy_from_slice(&directory);
    for e in &entries[..entries.len() - 2] {
        let bytes = &payloads.by_type[&e.section_type];
        image[e.offset as usize..e.end() as usize].copy_from_slice(bytes);
    }
    for i in 0..blocks as usize {
        let c = crc32c(&image[i * PAGE_ALIGN..(i + 1) * PAGE_ALIGN]);
        let at = cs_off as usize + i * 4;
        image[at..at + 4].copy_from_slice(&c.to_le_bytes());
    }
    let ft = ft_off as usize;
    image[ft..ft + 8].copy_from_slice(&file_size.to_le_bytes());
    image[ft + 8..ft + 16].copy_from_slice(&header.directory_offset.to_le_bytes());
    image[ft + 16..ft + 20].copy_from_slice(&header.section_count.to_le_bytes());
    let c = crc32c(&image[ft..ft + 24]);
    image[ft + 24..ft + 28].copy_from_slice(&c.to_le_bytes());
    Ok((header, image))
}

/// Write a segment image to `out_path`.
///
/// `directory` must be the exact `section_table.bin` bytes (or equivalent encode).
/// Generated sections (`BLOCK_CHECKSUM`, `FOOTER`) are filled when options say so.
pub fn write_segment(
    out_path: &Path,
    directory: &[u8],
    payloads: &FixturePayloads,
    mut opts: WriteOptions,
) -> Result<FileHeaderV1, WriteError> {
    let entries = parse_directory(directory)?;
    if directory.len() != entries.len() * DIR_ENTRY_BYTES {
        return Err(WriteError::TableLen(directory.len()));
    }

    let file_size = entries
        .iter()
        .map(SectionEntryV1::end)
        .max()
        .unwrap_or(HEADER_BYTES as u64);
    // Footer length may already include pad to file_size in the directory.
    let file_size = align_up(file_size, PAGE_ALIGN as u64);

    opts.header.section_count = entries.len() as u32;
    opts.header.directory_offset = PAGE_ALIGN as u64;
    opts.header.file_size = file_size;
    if opts.header.record_count == 0 {
        if let Some(rec) = entries
            .iter()
            .find(|e| e.section_type == super::section::SEC_RECORD_TABLE)
        {
            opts.header.record_count = rec.item_count;
            opts.header.code_count = rec.item_count;
        }
    }

    // Sparse-friendly: preallocate then punch payloads.
    {
        let f = File::create(out_path)?;
        f.set_len(file_size)?;
    }

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(out_path)?;

    // Header (CRC filled by encode_header).
    let header_bytes = encode_header(&opts.header);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header_bytes)?;

    // Directory at page 1.
    file.seek(SeekFrom::Start(opts.header.directory_offset))?;
    file.write_all(directory)?;

    // Payloads.
    for e in &entries {
        if e.section_type == SEC_BLOCK_CHECKSUM || e.section_type == SEC_FOOTER {
            continue;
        }
        let bytes = payloads
            .by_type
            .get(&e.section_type)
            .ok_or(WriteError::MissingPayload(e.section_type))?;
        if bytes.len() as u64 != e.length {
            return Err(WriteError::PayloadLen {
                ty: e.section_type,
                got: bytes.len(),
                want: e.length,
            });
        }
        file.seek(SeekFrom::Start(e.offset))?;
        file.write_all(bytes)?;
    }

    if opts.fill_checksum {
        if let Some(cs) = entries
            .iter()
            .find(|e| e.section_type == SEC_BLOCK_CHECKSUM)
        {
            write_block_checksum(&mut file, cs)?;
        }
    }

    if opts.fill_footer {
        if let Some(ft) = entries.iter().find(|e| e.section_type == SEC_FOOTER) {
            write_footer(
                &mut file,
                ft,
                opts.header.file_size,
                opts.header.directory_offset,
                opts.header.section_count,
            )?;
        }
    }

    // Re-encode header with final file_size (already set) — ensure CRC current.
    let header_bytes = encode_header(&opts.header);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header_bytes)?;
    file.sync_all()?;

    Ok(opts.header)
}

fn write_block_checksum(file: &mut File, cs: &SectionEntryV1) -> Result<(), WriteError> {
    let block = PAGE_ALIGN as u64;
    let cover_end = cs.offset;
    let n_blocks = (cover_end / block) as usize;
    if cs.item_count as usize != n_blocks || cs.length as usize != n_blocks * 4 {
        return Err(WriteError::Msg(format!(
            "checksum section shape: items={} len={} expected blocks={n_blocks}",
            cs.item_count, cs.length
        )));
    }
    let mut table = Vec::with_capacity(n_blocks * 4);
    let mut buf = vec![0u8; PAGE_ALIGN];
    for i in 0..n_blocks {
        let off = i as u64 * block;
        file.seek(SeekFrom::Start(off))?;
        file.read_exact(&mut buf)?;
        let c = crc32c(&buf);
        table.extend_from_slice(&c.to_le_bytes());
    }
    file.seek(SeekFrom::Start(cs.offset))?;
    file.write_all(&table)?;
    Ok(())
}

fn write_footer(
    file: &mut File,
    ft: &SectionEntryV1,
    file_size: u64,
    directory_offset: u64,
    section_count: u32,
) -> Result<(), WriteError> {
    let mut body = vec![0u8; ft.length as usize];
    body[0..8].copy_from_slice(&file_size.to_le_bytes());
    body[8..16].copy_from_slice(&directory_offset.to_le_bytes());
    body[16..20].copy_from_slice(&section_count.to_le_bytes());
    let c = crc32c(&body[0..24]);
    body[24..28].copy_from_slice(&c.to_le_bytes());
    file.seek(SeekFrom::Start(ft.offset))?;
    file.write_all(&body)?;
    Ok(())
}

/// Replay `section_table.bin` bytes and compare to `encode_directory(parse(...))`.
pub fn directory_bytes_stable(directory: &[u8]) -> Result<(), WriteError> {
    let entries = parse_directory(directory)?;
    let again = encode_directory(&entries);
    if again != directory {
        return Err(WriteError::Msg(
            "section_table.bin is not a stable encode of its own parse".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aurilex::section::{
        SEC_CODE_DICT_L0, SEC_SHORT_PREFIX_ROWS, SEC_SHORT_PREFIX_ROW_OFF, SEC_SHORT_PREFIX_SLOT,
    };
    use tempfile::tempdir;

    fn tiny_directory() -> (Vec<SectionEntryV1>, FixturePayloads) {
        // Minimal hot zone: header + dir page + one aligned L0 payload.
        let l0 = vec![0u8; 16];
        let entries = vec![
            SectionEntryV1 {
                section_type: SEC_CODE_DICT_L0,
                section_version: 1,
                encoding: 14,
                offset: 8192,
                length: l0.len() as u64,
                item_count: 4,
                item_stride: 4,
                checksum_index: 0,
            },
            SectionEntryV1 {
                section_type: SEC_BLOCK_CHECKSUM,
                section_version: 1,
                encoding: 9,
                offset: 12288,
                length: 12, // 3 blocks × 4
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
        // checksum cover_end must be 12288 = 3*4096
        let mut payloads = FixturePayloads::default();
        payloads.insert(SEC_CODE_DICT_L0, l0);
        (entries, payloads)
    }

    #[test]
    fn content_identity_is_deterministic_and_content_sensitive() {
        use crate::aurilex::section::{SEC_RECORD_TABLE, SEC_WAVELET_BITS};
        let (entries, mut p) = tiny_directory();
        let dir = encode_directory(&entries);
        p.insert(SEC_RECORD_TABLE, vec![1, 2, 3]);
        let a = content_identity(&dir, &p);
        assert_eq!(a, content_identity(&dir, &p));
        assert_eq!(a.0[6] >> 4, 8, "RFC 9562 version 8");
        assert_eq!(a.0[8] >> 6, 0b10, "RFC 9562 variant");
        assert_ne!(a.0, a.1);
        // Index-only change: new segment, same dataset.
        p.insert(SEC_WAVELET_BITS, vec![9]);
        let b = content_identity(&dir, &p);
        assert_ne!(a.0, b.0);
        assert_eq!(a.1, b.1);
        // Content change: both change.
        p.insert(SEC_RECORD_TABLE, vec![1, 2, 4]);
        let c = content_identity(&dir, &p);
        assert_ne!(b.0, c.0);
        assert_ne!(b.1, c.1);
    }

    #[test]
    fn writes_shell_with_checksum_and_footer() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("tiny.alx");
        let (entries, payloads) = tiny_directory();
        let table = encode_directory(&entries);
        let mut header = FileHeaderV1::default();
        header.record_count = 4;
        header.code_count = 4;
        let h = write_segment(
            &out,
            &table,
            &payloads,
            WriteOptions {
                header,
                fill_checksum: true,
                fill_footer: true,
            },
        )
        .unwrap();
        assert_eq!(h.section_count, 3);
        assert_eq!(h.file_size, 20480);
        let bytes = fs::read(&out).unwrap();
        assert_eq!(&bytes[0..8], b"AURILEX1");
        assert_eq!(
            u32::from_le_bytes(bytes[148..152].try_into().unwrap()),
            crate::aurilex::constants::NORM_PINYIN_SURFACE_V1
        );
    }

    #[test]
    fn phase3_table_roundtrip_if_present() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("data/v8-wm-probe/phase3/section_table.bin");
        if !root.exists() {
            return;
        }
        let table = fs::read(&root).unwrap();
        directory_bytes_stable(&table).unwrap();
        assert_eq!(table.len(), 12 * DIR_ENTRY_BYTES);
        // Unused packed constants keep the API surface honest in this crate.
        let _ = (
            SEC_SHORT_PREFIX_SLOT,
            SEC_SHORT_PREFIX_ROW_OFF,
            SEC_SHORT_PREFIX_ROWS,
        );
    }
}
