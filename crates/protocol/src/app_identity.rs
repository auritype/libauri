//! Application identity tables and normalization (REQ-4 FR-6 / FR-7 / FR-8).
//!
//! The configuration plane loads TOML into [`AppIdentitySnapshot`]. This module
//! only matches strings. It does not read files.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Immutable alias, reject, and system-surface tables.
///
/// Alias keys and member strings are lowercase. `reject` and `surface` are
/// lowercase tokens compared after mechanical normalization and alias lookup.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AppIdentitySnapshot {
    alias: BTreeMap<String, String>,
    reject: BTreeSet<String>,
    surface: BTreeSet<String>,
}

impl AppIdentitySnapshot {
    pub fn new(
        alias: BTreeMap<String, String>,
        reject: BTreeSet<String>,
        surface: BTreeSet<String>,
    ) -> Self {
        Self {
            alias,
            reject,
            surface,
        }
    }

    pub fn alias(&self) -> &BTreeMap<String, String> {
        &self.alias
    }

    pub fn reject(&self) -> &BTreeSet<String> {
        &self.reject
    }

    pub fn surface(&self) -> &BTreeSet<String> {
        &self.surface
    }

    /// Map one already-mechanical token through the alias table.
    ///
    /// Unknown tokens stay themselves. This does not apply reject or surface.
    pub fn canonical_token(&self, token: &str) -> String {
        let key = token.trim().to_lowercase();
        self.alias.get(&key).cloned().unwrap_or(key)
    }

    /// Resolve the host identity for one focus.
    pub fn resolve(&self, raw: &RawAppIdentity) -> ResolvedIdentity {
        let candidates = [
            raw.app_id.as_deref(),
            process_candidate(raw.process_name.as_deref(), raw.appimage.as_deref()),
            raw.wm_class.as_deref(),
        ];
        for candidate in candidates.into_iter().flatten() {
            let Some(token) = mechanical_token(candidate) else {
                continue;
            };
            let id = self.canonical_token(&token);
            if self.reject.contains(&id) {
                continue;
            }
            if self.surface.contains(&id) {
                return ResolvedIdentity::Surface(id);
            }
            return ResolvedIdentity::Business(id);
        }
        ResolvedIdentity::Unavailable
    }
}

/// Strings the platform observed for one focus. Empty fields are skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawAppIdentity {
    /// Wayland `app_id` or desktop-file id. Tried first.
    pub app_id: Option<String>,
    /// Process image name, or a path. Tried when `app_id` does not resolve.
    pub process_name: Option<String>,
    /// X11 `WM_CLASS` class. Tried last.
    pub wm_class: Option<String>,
    /// `APPIMAGE` path. Used when `process_name` is an AppImage mount path.
    pub appimage: Option<String>,
}

/// Identity after FR-7. `Business` and `Surface` carry the canonical id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedIdentity {
    Business(String),
    Surface(String),
    Unavailable,
}

fn process_candidate<'a>(
    process_name: Option<&'a str>,
    appimage: Option<&'a str>,
) -> Option<&'a str> {
    let process = process_name?;
    if is_appimage_mount(process) {
        return appimage;
    }
    Some(process)
}

fn mechanical_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = if is_appimage_mount(trimmed) {
        return None;
    } else if trimmed.contains('/') || trimmed.contains('\\') {
        file_stem(trimmed)
    } else {
        trimmed.to_string()
    };
    let lower = base.to_lowercase();
    if lower.is_empty() || matches!(lower.as_str(), "bwrap" | "flatpak" | "snap") {
        return None;
    }
    if let Some(pkg) = snap_package(&lower) {
        return Some(pkg);
    }
    Some(lower)
}

fn is_appimage_mount(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized.contains("/tmp/.mount_") || normalized.contains("/.mount_")
}

fn file_stem(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// `snap.<pkg>.<cmd>` → `<pkg>`. Other strings are unchanged.
fn snap_package(lower: &str) -> Option<String> {
    let mut parts = lower.split('.');
    if parts.next() != Some("snap") {
        return None;
    }
    let pkg = parts.next()?;
    if pkg.is_empty() || parts.next().is_none() {
        return None;
    }
    Some(pkg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AppIdentitySnapshot {
        let mut alias = BTreeMap::new();
        alias.insert("code".into(), "code".into());
        alias.insert("code.exe".into(), "code".into());
        alias.insert("com.visualstudio.code".into(), "code".into());
        let reject = BTreeSet::from([
            "bwrap".into(),
            "gnome-shell".into(),
            "applicationframehost.exe".into(),
        ]);
        let surface = BTreeSet::from([
            "gnome-control-center".into(),
            "systemsettings".into(),
            "systemsettings.exe".into(),
        ]);
        AppIdentitySnapshot::new(alias, reject, surface)
    }

    #[test]
    fn vscode_names_share_one_id_and_codium_does_not() {
        let snap = sample();
        for raw in ["code", "Code.EXE", "com.visualstudio.code"] {
            assert_eq!(
                snap.resolve(&RawAppIdentity {
                    process_name: Some(raw.into()),
                    ..RawAppIdentity::default()
                }),
                ResolvedIdentity::Business("code".into()),
                "{raw}"
            );
        }
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("com.vscodium.codium".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("com.vscodium.codium".into())
        );
    }

    #[test]
    fn appimage_mount_without_stable_name_is_unavailable() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("/tmp/.mount_Abc123/usr/bin/code".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Unavailable
        );
    }

    #[test]
    fn appimage_file_name_is_used_when_mount_path_is_discarded() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("/tmp/.mount_Abc123/usr/bin/code".into()),
                appimage: Some("/home/user/Code.AppImage".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code.appimage".into())
        );
    }

    #[test]
    fn wrappers_and_host_processes_are_unavailable() {
        let snap = sample();
        for raw in ["bwrap", "gnome-shell", "ApplicationFrameHost.exe", "snap"] {
            assert_eq!(
                snap.resolve(&RawAppIdentity {
                    process_name: Some(raw.into()),
                    ..RawAppIdentity::default()
                }),
                ResolvedIdentity::Unavailable,
                "{raw}"
            );
        }
    }

    #[test]
    fn snap_prefix_resolves_through_the_alias_table() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("snap.code.code".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
    }

    #[test]
    fn app_id_wins_over_a_wrapper_process_name() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("com.visualstudio.code".into()),
                process_name: Some("bwrap".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
    }

    #[test]
    fn settings_windows_are_surfaces() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                process_name: Some("gnome-control-center".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Surface("gnome-control-center".into())
        );
    }

    #[test]
    fn rejected_app_id_falls_through_to_wm_class() {
        let snap = sample();
        assert_eq!(
            snap.resolve(&RawAppIdentity {
                app_id: Some("gnome-shell".into()),
                wm_class: Some("code".into()),
                ..RawAppIdentity::default()
            }),
            ResolvedIdentity::Business("code".into())
        );
    }
}
