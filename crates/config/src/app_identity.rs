//! Load `app-identity.d/*.toml` into an [`AppIdentitySnapshot`].
//!
//! System directory first, then the user directory. Files in each directory
//! are merged in file-name order. A repeated alias `id` replaces that group.
//! `reject` and `surface` accumulate. A parse failure keeps the last snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use auri_protocol::AppIdentitySnapshot;

/// Packaged drop-in directory (Linux). Missing on other platforms is OK.
pub const DEFAULT_SYSTEM_APP_IDENTITY_DIR: &str = "/usr/share/auritype/config/app-identity.d";

const DIR_NAME: &str = "app-identity.d";

const BUNDLED: &str = include_str!("../bundled/00-base.toml");

/// Where drop-in fragments are read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentityPaths {
    pub system_dir: PathBuf,
    pub user_dir: PathBuf,
}

impl AppIdentityPaths {
    pub fn discover() -> Self {
        let user_dir = xdg_config_home()
            .join(crate::context::APP_DIR_NAME)
            .join(DIR_NAME);
        Self {
            system_dir: PathBuf::from(DEFAULT_SYSTEM_APP_IDENTITY_DIR),
            user_dir,
        }
    }
}

#[derive(Debug)]
pub enum AppIdentityLoadError {
    Io { path: PathBuf, source: io::Error },
    Parse { path: PathBuf, message: String },
}

impl std::fmt::Display for AppIdentityLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "read {}: {source}", path.display()),
            Self::Parse { path, message } => {
                write!(f, "parse {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for AppIdentityLoadError {}

/// Last successfully loaded tables. Reload failure leaves `snapshot` in place.
#[derive(Debug, Clone)]
pub struct AppIdentityTables {
    paths: AppIdentityPaths,
    snapshot: AppIdentitySnapshot,
    stamp: Vec<FileStamp>,
}

impl AppIdentityTables {
    /// Load drop-ins. A missing directory is empty. The bundled fragment is
    /// always the base layer. The first failed open uses that bundled fragment
    /// alone.
    pub fn open(paths: AppIdentityPaths) -> Self {
        match merge_layers(&paths) {
            Ok((snapshot, stamp)) => Self {
                paths,
                snapshot,
                stamp,
            },
            Err(err) => {
                tracing::error!("app identity load failed, using bundled tables: {err}");
                Self {
                    paths,
                    snapshot: bundled_snapshot(),
                    stamp: Vec::new(),
                }
            }
        }
    }

    pub fn snapshot(&self) -> &AppIdentitySnapshot {
        &self.snapshot
    }

    /// Re-read both directories. `Ok(false)` means the snapshot did not change.
    /// Parse or IO errors keep the previous snapshot.
    pub fn reload(&mut self) -> Result<bool, AppIdentityLoadError> {
        let (snapshot, stamp) = merge_layers(&self.paths)?;
        if snapshot == self.snapshot && stamp == self.stamp {
            return Ok(false);
        }
        let changed = snapshot != self.snapshot;
        self.snapshot = snapshot;
        self.stamp = stamp;
        Ok(changed)
    }
}

/// Bundled copy of `crates/config/bundled/00-base.toml` (libauri-owned default).
pub fn bundled_snapshot() -> AppIdentitySnapshot {
    parse_fragment(Path::new("00-base.toml"), BUNDLED)
        .expect("bundled app-identity fragment must parse")
        .finish()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Debug)]
struct IdentityFile {
    alias: Vec<AliasGroup>,
    reject: Vec<String>,
    surface: Vec<String>,
}

#[derive(Debug)]
struct AliasGroup {
    id: String,
    matches: Vec<String>,
}

#[derive(Debug, Default)]
struct Builder {
    /// alias id → match tokens, replaced wholesale when the same id appears again.
    groups: BTreeMap<String, Vec<String>>,
    reject: BTreeSet<String>,
    surface: BTreeSet<String>,
}

impl Builder {
    fn apply_file(&mut self, file: IdentityFile) {
        for group in file.alias {
            let id = group.id.trim().to_lowercase();
            if id.is_empty() {
                continue;
            }
            let matches = group
                .matches
                .iter()
                .map(|token| token.trim().to_lowercase())
                .filter(|token| !token.is_empty())
                .collect();
            self.groups.insert(id, matches);
        }
        for token in file.reject {
            let token = token.trim().to_lowercase();
            if !token.is_empty() {
                self.reject.insert(token);
            }
        }
        for token in file.surface {
            let token = token.trim().to_lowercase();
            if !token.is_empty() {
                self.surface.insert(token);
            }
        }
    }

    fn finish(self) -> AppIdentitySnapshot {
        let mut alias = BTreeMap::new();
        for (id, matches) in self.groups {
            for token in matches {
                alias.insert(token, id.clone());
            }
        }
        AppIdentitySnapshot::new(alias, self.reject, self.surface)
    }
}

fn merge_layers(
    paths: &AppIdentityPaths,
) -> Result<(AppIdentitySnapshot, Vec<FileStamp>), AppIdentityLoadError> {
    let mut builder = bundled_builder();
    let mut stamp = Vec::new();
    for dir in [&paths.system_dir, &paths.user_dir] {
        apply_dir(&mut builder, dir, &mut stamp)?;
    }
    Ok((builder.finish(), stamp))
}

fn bundled_builder() -> Builder {
    parse_fragment(Path::new("00-base.toml"), BUNDLED).expect("bundled app-identity fragment")
}

fn apply_dir(
    builder: &mut Builder,
    dir: &Path,
    stamp: &mut Vec<FileStamp>,
) -> Result<(), AppIdentityLoadError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(AppIdentityLoadError::Io {
                path: dir.to_path_buf(),
                source: err,
            });
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| AppIdentityLoadError::Io {
            path: dir.to_path_buf(),
            source: err,
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        files.push(path);
    }
    files.sort();
    for path in files {
        let meta = fs::metadata(&path).map_err(|err| AppIdentityLoadError::Io {
            path: path.clone(),
            source: err,
        })?;
        let text = fs::read_to_string(&path).map_err(|err| AppIdentityLoadError::Io {
            path: path.clone(),
            source: err,
        })?;
        let fragment = parse_fragment(&path, &text)?;
        builder.apply_file(fragment_file(fragment));
        stamp.push(FileStamp {
            path,
            modified: meta.modified().ok(),
            len: meta.len(),
        });
    }
    Ok(())
}

fn parse_fragment(path: &Path, text: &str) -> Result<Builder, AppIdentityLoadError> {
    let value: toml::Value = toml::from_str(text).map_err(|err| AppIdentityLoadError::Parse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    let table = value
        .as_table()
        .ok_or_else(|| AppIdentityLoadError::Parse {
            path: path.to_path_buf(),
            message: "app identity fragment must be a table".into(),
        })?;
    let mut reject = string_list(path, table.get("reject"))?;
    let mut surface = string_list(path, table.get("surface"))?;
    let alias = alias_groups(path, table.get("alias"), &mut reject, &mut surface)?;
    let file = IdentityFile {
        alias,
        reject,
        surface,
    };
    let mut builder = Builder::default();
    builder.apply_file(file);
    Ok(builder)
}

fn alias_groups(
    path: &Path,
    value: Option<&toml::Value>,
    reject: &mut Vec<String>,
    surface: &mut Vec<String>,
) -> Result<Vec<AliasGroup>, AppIdentityLoadError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| AppIdentityLoadError::Parse {
            path: path.to_path_buf(),
            message: "alias must be an array of tables".into(),
        })?;
    let mut groups = Vec::with_capacity(items.len());
    for item in items {
        let item = item.as_table().ok_or_else(|| AppIdentityLoadError::Parse {
            path: path.to_path_buf(),
            message: "alias entry must be a table".into(),
        })?;
        let id = item
            .get("id")
            .and_then(|id| id.as_str())
            .unwrap_or("")
            .to_string();
        let matches = string_list(path, item.get("match"))?;
        // Keys placed after `[[alias]]` belong to that entry in TOML. Hoist them.
        reject.extend(string_list(path, item.get("reject"))?);
        surface.extend(string_list(path, item.get("surface"))?);
        groups.push(AliasGroup { id, matches });
    }
    Ok(groups)
}

fn string_list(
    path: &Path,
    value: Option<&toml::Value>,
) -> Result<Vec<String>, AppIdentityLoadError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| AppIdentityLoadError::Parse {
            path: path.to_path_buf(),
            message: "expected an array of strings".into(),
        })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(AppIdentityLoadError::Parse {
                path: path.to_path_buf(),
                message: "expected an array of strings".into(),
            });
        };
        out.push(text.to_string());
    }
    Ok(out)
}

fn fragment_file(builder: Builder) -> IdentityFile {
    IdentityFile {
        alias: builder
            .groups
            .into_iter()
            .map(|(id, matches)| AliasGroup { id, matches })
            .collect(),
        reject: builder.reject.into_iter().collect(),
        surface: builder.surface.into_iter().collect(),
    }
}

fn xdg_config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_protocol::{RawAppIdentity, ResolvedIdentity};

    fn write(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn bundled_maps_vscode_and_leaves_codium_alone() {
        let snap = bundled_snapshot();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("com.visualstudio.code".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("code.exe".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("com.vscodium.codium".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("com.vscodium.codium".into())
        );
        assert!(snap.surface().contains("gnome-control-center"));
        assert!(snap.surface().contains("com.auritype.setup"));
        assert!(snap.surface().contains("com.auritype.setup.devel"));
        assert!(snap.surface().contains("auritype-pinyin-setup"));
        assert!(snap.surface().contains("lxqt-config"));
        assert!(snap.surface().contains("ukui-control-center"));
        assert!(snap.surface().contains("dde-control-center"));
        assert!(snap.surface().contains("kscreenlocker_greet"));
        assert!(snap.reject().contains("applicationframehost.exe"));
    }

    #[test]
    fn empty_dirs_use_the_bundled_fragment() {
        let root = std::env::temp_dir().join(format!("auri-app-id-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let system = root.join("system");
        let user = root.join("user");
        fs::create_dir_all(&system).unwrap();
        fs::create_dir_all(&user).unwrap();
        let tables = AppIdentityTables::open(AppIdentityPaths {
            system_dir: system,
            user_dir: user,
        });
        assert_eq!(tables.snapshot(), &bundled_snapshot());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn user_fragment_replaces_an_alias_group_and_adds_a_surface() {
        let root = std::env::temp_dir().join(format!("auri-app-id-over-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let system = root.join("system");
        let user = root.join("user");
        write(
            &system,
            "00-base.toml",
            r#"
[[alias]]
id = "code"
match = ["code", "com.visualstudio.code"]
surface = ["gnome-control-center"]
"#,
        );
        write(
            &user,
            "10-local.toml",
            r#"
[[alias]]
id = "code"
match = ["code-insiders"]
surface = ["ukui-control-center"]
"#,
        );
        let tables = AppIdentityTables::open(AppIdentityPaths {
            system_dir: system,
            user_dir: user,
        });
        let snap = tables.snapshot();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("code-insiders".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("com.visualstudio.code".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("com.visualstudio.code".into())
        );
        assert!(snap.surface().contains("gnome-control-center"));
        assert!(snap.surface().contains("ukui-control-center"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn broken_reload_keeps_the_previous_snapshot() {
        let root = std::env::temp_dir().join(format!("auri-app-id-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let system = root.join("system");
        let user = root.join("user");
        fs::create_dir_all(&user).unwrap();
        write(
            &system,
            "00-extra.toml",
            "surface = [\"ukui-control-center\"]\n",
        );
        let mut tables = AppIdentityTables::open(AppIdentityPaths {
            system_dir: system.clone(),
            user_dir: user,
        });
        let before = tables.snapshot().clone();
        assert!(before.surface().contains("ukui-control-center"));
        write(&system, "90-broken.toml", "alias = [\n");
        let err = tables.reload().expect_err("broken fragment");
        assert!(err.to_string().contains("90-broken.toml"));
        assert_eq!(tables.snapshot(), &before);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn first_open_with_a_broken_file_falls_back_to_bundled() {
        let root = std::env::temp_dir().join(format!("auri-app-id-first-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let system = root.join("system");
        write(&system, "00-broken.toml", "[[alias]\n");
        let tables = AppIdentityTables::open(AppIdentityPaths {
            system_dir: system,
            user_dir: root.join("missing-user"),
        });
        assert_eq!(tables.snapshot(), &bundled_snapshot());
        let _ = fs::remove_dir_all(&root);
    }
}
