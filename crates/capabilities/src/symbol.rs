//! SymbolPad catalog browse + MRU recent (independent of emoji ROW3 path).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use auri_symbol_format::{SymbolCatalog, MAX_SURFACE_BYTES};

pub const SYMBOL_RECENT_CAPACITY: usize = 16;
pub const SYMBOL_RECENT_MAGIC: &[u8; 8] = b"AURISMR1";
pub const SYMBOL_RECENT_VERSION: u16 = 1;
const MAX_RECENT_FILE_BYTES: usize = 8 * 1024;

static CATALOG: OnceLock<SymbolCatalog> = OnceLock::new();
static RECENT: OnceLock<Mutex<SymbolRecent>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSymbolItem {
    pub id: u64,
    pub category: u16,
    pub surface: String,
    pub sort_order: u32,
}

#[derive(Debug, Clone)]
pub struct SymbolRecent {
    path: PathBuf,
    /// MRU front = most recent; stores surface strings.
    items: Vec<String>,
}

impl SymbolRecent {
    pub fn open(path: PathBuf) -> Self {
        let items = load_recent(&path).unwrap_or_default();
        Self { path, items }
    }

    pub fn list(&self) -> &[String] {
        &self.items
    }

    pub fn record(&mut self, surface: &str) {
        if surface.is_empty() || surface.len() > MAX_SURFACE_BYTES {
            return;
        }
        if surface.as_bytes().contains(&0) {
            return;
        }
        self.items.retain(|s| s != surface);
        self.items.insert(0, surface.to_string());
        if self.items.len() > SYMBOL_RECENT_CAPACITY {
            self.items.truncate(SYMBOL_RECENT_CAPACITY);
        }
        let _ = save_recent(&self.path, &self.items);
    }
}

fn load_recent(path: &Path) -> Option<Vec<String>> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_RECENT_FILE_BYTES || bytes.len() < 12 {
        return None;
    }
    if &bytes[..8] != SYMBOL_RECENT_MAGIC {
        return None;
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != SYMBOL_RECENT_VERSION {
        return None;
    }
    let count = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
    if count > SYMBOL_RECENT_CAPACITY {
        return None;
    }
    let mut pos = 12;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > bytes.len() {
            return None;
        }
        let len = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos += 2;
        if pos + len > bytes.len() || len == 0 || len > MAX_SURFACE_BYTES {
            return None;
        }
        let s = std::str::from_utf8(&bytes[pos..pos + len]).ok()?.to_string();
        pos += len;
        items.push(s);
    }
    Some(items)
}

fn save_recent(path: &Path, items: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(SYMBOL_RECENT_MAGIC);
    buf.extend_from_slice(&SYMBOL_RECENT_VERSION.to_le_bytes());
    buf.extend_from_slice(&(items.len() as u16).to_le_bytes());
    for s in items {
        let len = s.len() as u16;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn init_symbol_catalog(catalog: SymbolCatalog) {
    let _ = CATALOG.set(catalog);
}

pub fn init_symbol_recent(path: PathBuf) {
    let _ = RECENT.set(Mutex::new(SymbolRecent::open(path)));
}

pub fn catalog() -> Option<&'static SymbolCatalog> {
    CATALOG.get()
}

pub fn browse_symbols(
    category: u16,
    offset: usize,
    limit: usize,
) -> Option<(usize, Vec<OwnedSymbolItem>)> {
    let cat = catalog()?;
    let (total, items) = cat.browse(category, offset, limit).ok()?;
    let owned = items
        .into_iter()
        .map(|i| OwnedSymbolItem {
            id: i.id,
            category: i.category,
            surface: i.surface.to_string(),
            sort_order: i.sort_order,
        })
        .collect();
    Some((total, owned))
}

pub fn resolve_symbol(id: u64) -> Option<String> {
    catalog()?.resolve(id).map(str::to_string)
}

pub fn resolve_symbol_id_by_surface(surface: &str) -> Option<u64> {
    catalog()?.resolve_by_surface(surface)
}

pub fn list_recent_symbols() -> Vec<String> {
    RECENT
        .get()
        .and_then(|m| m.lock().ok().map(|g| g.list().to_vec()))
        .unwrap_or_default()
}

pub fn record_symbol_use(id: u64) {
    let Some(surface) = resolve_symbol(id) else {
        return;
    };
    record_symbol_use_surface(&surface);
}

pub fn record_symbol_use_surface(surface: &str) {
    if let Some(lock) = RECENT.get() {
        if let Ok(mut g) = lock.lock() {
            g.record(surface);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_symbol_format::{encode_catalog, SymbolSourceEntry, CAT_MATH};

    #[test]
    fn mru_reorder_and_cap() {
        let dir = std::env::temp_dir().join(format!(
            "auri-symbol-recent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("symbol-recent.bin");
        let mut recent = SymbolRecent::open(path.clone());
        recent.record("a");
        recent.record("b");
        recent.record("c");
        recent.record("a");
        assert_eq!(recent.list(), &["a".to_string(), "c".into(), "b".into()]);
        for i in 0..20 {
            recent.record(&format!("x{i}"));
        }
        assert_eq!(recent.list().len(), SYMBOL_RECENT_CAPACITY);
        let reloaded = SymbolRecent::open(path);
        assert_eq!(reloaded.list().len(), SYMBOL_RECENT_CAPACITY);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn browse_via_init() {
        let bytes = encode_catalog(&[SymbolSourceEntry {
            key: "leq",
            category: CAT_MATH,
            surface: "≤",
            sort_order: 1,
        }])
        .unwrap();
        if catalog().is_none() {
            init_symbol_catalog(SymbolCatalog::load_bytes(bytes).unwrap());
            let (total, page) = browse_symbols(CAT_MATH, 0, 8).unwrap();
            assert_eq!(total, 1);
            assert_eq!(page[0].surface, "≤");
        }
    }
}
