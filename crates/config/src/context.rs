//! ConfigContext — Configuration Plane last-known handle (analog of ContextMirror).
//!
//! Owns profile paths and the loaded `CoreConfig`. Publishes values for the
//! C-ABI assembly to inject via `Scheduler::set_config`. Kernel MUST NOT
//! depend on this module.
//!
//! Default user file: `~/.config/auritype/config.toml`
//! (`$XDG_CONFIG_HOME/auritype/config.toml` when set).
//! Override: `AURI_CONFIG_PATH`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{
    apply_auri_config_file, parse_auri_config_file, CoreConfig, CoreConfigParse, OutputScript,
    PunctWidth,
};

/// Directory name under XDG config/data homes.
pub const APP_DIR_NAME: &str = "auritype";
/// User overlay file name under the app config directory.
pub const USER_CONFIG_FILE_NAME: &str = "config.toml";
/// Packaged system overlay (Linux deb). Missing on other platforms is OK.
pub const DEFAULT_SYSTEM_CONFIG: &str = "/usr/share/auritype/config/config.toml";

/// Resolved profile locations. Config file and user-lexicon directory are independent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilePaths {
    pub config_file: PathBuf,
    pub userdict_dir: PathBuf,
    /// 段习惯落盘目录（`habit.bin`）。
    pub segment_habit_dir: PathBuf,
    /// 输入历史落盘目录（`history.bin`）。
    pub input_history_dir: PathBuf,
    pub system_template: PathBuf,
}

impl ProfilePaths {
    /// Discover paths from the environment.
    ///
    /// - User config: `AURI_CONFIG_PATH`, else `$XDG_CONFIG_HOME/auritype/config.toml`,
    ///   else `~/.config/auritype/config.toml`.
    /// - User lexicon: `$XDG_DATA_HOME/auritype/userdict`, else
    ///   `~/.local/share/auritype/userdict`.
    /// - Segment habit: `$XDG_DATA_HOME/auritype/segment_habit`.
    /// - Input history: `$XDG_DATA_HOME/auritype/input_history`.
    /// - System overlay: `AURI_SYSTEM_CONFIG_PATH`, else [`DEFAULT_SYSTEM_CONFIG`].
    pub fn discover() -> Self {
        let config_file = std::env::var_os("AURI_CONFIG_PATH")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                xdg_config_home()
                    .join(APP_DIR_NAME)
                    .join(USER_CONFIG_FILE_NAME)
            });
        let data = xdg_data_home().join(APP_DIR_NAME);
        let userdict_dir = data.join("userdict");
        let segment_habit_dir = data.join("segment_habit");
        let input_history_dir = data.join("input_history");
        let system_template = std::env::var_os("AURI_SYSTEM_CONFIG_PATH")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SYSTEM_CONFIG));
        Self {
            config_file,
            userdict_dir,
            segment_habit_dir,
            input_history_dir,
            system_template,
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn xdg_config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

fn xdg_data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigLoadError> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ConfigLoadError::Io {
            path: path.to_path_buf(),
            source: e,
        }),
    }
}

/// Load/parse failure. Missing user file is not an error (first-run defaults).
#[derive(Debug)]
pub enum ConfigLoadError {
    Io { path: PathBuf, source: io::Error },
    Parse(String),
    Validate(String),
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "read {}: {source}", path.display()),
            Self::Parse(msg) | Self::Validate(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse(_) | Self::Validate(_) => None,
        }
    }
}

/// Configuration Plane last-known: profile paths + loaded `CoreConfig`.
#[derive(Debug, Clone)]
pub struct ConfigContext {
    paths: ProfilePaths,
    core: CoreConfig,
    user_mtime: Option<SystemTime>,
    system_mtime: Option<SystemTime>,
}

impl ConfigContext {
    /// Open the discovered profile. Missing files use engine defaults.
    /// A corrupt user/system file on first open keeps defaults and logs.
    pub fn open() -> Self {
        Self::open_with(ProfilePaths::discover())
    }

    /// Open a caller-supplied profile (tests and AURI_* overrides).
    pub fn open_with(paths: ProfilePaths) -> Self {
        match load_merged(&paths) {
            Ok(loaded) => Self {
                paths,
                core: loaded.core,
                user_mtime: loaded.user_mtime,
                system_mtime: loaded.system_mtime,
            },
            Err(err) => {
                tracing::error!("config load failed, using defaults: {err}");
                let mut core = CoreConfig::default();
                fill_userdict_default(&mut core, &paths);
                fill_segment_habit_default(&mut core, &paths);
                fill_input_history_default(&mut core, &paths);
                Self {
                    paths,
                    core,
                    user_mtime: None,
                    system_mtime: None,
                }
            }
        }
    }

    pub fn paths(&self) -> &ProfilePaths {
        &self.paths
    }

    pub fn core_config(&self) -> &CoreConfig {
        &self.core
    }

    /// Re-read disks. Parse/validate failure leaves last-known intact.
    /// Returns `Ok(true)` when the effective `CoreConfig` changed.
    pub fn reload(&mut self) -> Result<bool, ConfigLoadError> {
        let loaded = load_merged(&self.paths)?;
        self.user_mtime = loaded.user_mtime;
        self.system_mtime = loaded.system_mtime;
        if loaded.core == self.core {
            return Ok(false);
        }
        self.core = loaded.core;
        Ok(true)
    }

    /// Reload only when user or system overlay mtime changed (or a file appeared).
    pub fn reload_if_changed(&mut self) -> Result<bool, ConfigLoadError> {
        let user_mtime = file_mtime(&self.paths.config_file);
        let system_mtime = file_mtime(&self.paths.system_template);
        if user_mtime == self.user_mtime && system_mtime == self.system_mtime {
            return Ok(false);
        }
        self.reload()
    }

    /// Write `punct_width` into the user overlay and keep last-known in sync.
    /// Panel toggle uses this so FocusIn mtime reload does not revert the switch.
    pub fn persist_punct_width(&mut self, width: PunctWidth) -> Result<(), ConfigLoadError> {
        self.core.output.punct_width = width;
        patch_user_ui_integer(
            &self.paths.config_file,
            "punct_width",
            match width {
                PunctWidth::Half => 0,
                PunctWidth::Full => 1,
            },
        )?;
        self.user_mtime = file_mtime(&self.paths.config_file);
        Ok(())
    }

    /// Write `output_script` into the user overlay and keep last-known in sync.
    pub fn persist_output_script(&mut self, script: OutputScript) -> Result<(), ConfigLoadError> {
        self.core.output.output_script = script;
        patch_user_ui_integer(
            &self.paths.config_file,
            "output_script",
            match script {
                OutputScript::Simplified => 0,
                OutputScript::Traditional => 1,
            },
        )?;
        self.user_mtime = file_mtime(&self.paths.config_file);
        Ok(())
    }

    /// Write `init_chinese` into the user overlay and keep last-known in sync.
    /// Shift / panel 中英切换与偏好「输入模式」共用此字段。
    pub fn persist_init_chinese(&mut self, init_chinese: bool) -> Result<(), ConfigLoadError> {
        self.core.init_chinese = init_chinese;
        patch_user_ui_bool(&self.paths.config_file, "init_chinese", init_chinese)?;
        self.user_mtime = file_mtime(&self.paths.config_file);
        Ok(())
    }
}

struct LoadedConfig {
    core: CoreConfig,
    user_mtime: Option<SystemTime>,
    system_mtime: Option<SystemTime>,
}

fn fill_userdict_default(cfg: &mut CoreConfig, paths: &ProfilePaths) {
    match cfg.user_dict_path.as_deref() {
        None | Some("") => {
            cfg.user_dict_path = Some(paths.userdict_dir.to_string_lossy().into_owned());
        }
        Some(_) => {}
    }
}

fn fill_segment_habit_default(cfg: &mut CoreConfig, paths: &ProfilePaths) {
    match cfg.segment_habit_path.as_deref() {
        None | Some("") => {
            cfg.segment_habit_path = Some(paths.segment_habit_dir.to_string_lossy().into_owned());
        }
        Some(_) => {}
    }
}

fn fill_input_history_default(cfg: &mut CoreConfig, paths: &ProfilePaths) {
    match cfg.input_history_path.as_deref() {
        None | Some("") => {
            cfg.input_history_path = Some(paths.input_history_dir.to_string_lossy().into_owned());
        }
        Some(_) => {}
    }
}

fn overlay_text(cfg: &mut CoreConfig, text: &str) -> Result<(), ConfigLoadError> {
    let file = parse_auri_config_file(text).map_err(ConfigLoadError::Parse)?;
    *cfg = apply_auri_config_file(cfg.clone(), file);
    Ok(())
}

fn load_merged(paths: &ProfilePaths) -> Result<LoadedConfig, ConfigLoadError> {
    let mut core = CoreConfig::default();
    if let Some(text) = read_optional(&paths.system_template)? {
        overlay_text(&mut core, &text)?;
    }
    if let Some(text) = read_optional(&paths.config_file)? {
        overlay_text(&mut core, &text)?;
    }
    fill_userdict_default(&mut core, paths);
    fill_segment_habit_default(&mut core, paths);
    fill_input_history_default(&mut core, paths);
    core.validate()
        .map_err(|e| ConfigLoadError::Validate(e.to_string()))?;
    Ok(LoadedConfig {
        core,
        user_mtime: file_mtime(&paths.config_file),
        system_mtime: file_mtime(&paths.system_template),
    })
}

fn patch_user_ui_integer(path: &Path, key: &str, value: i64) -> Result<(), ConfigLoadError> {
    patch_user_ui_value(path, key, toml::Value::Integer(value))
}

fn patch_user_ui_bool(path: &Path, key: &str, value: bool) -> Result<(), ConfigLoadError> {
    patch_user_ui_value(path, key, toml::Value::Boolean(value))
}

fn resolve_config_target(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        match fs::read_link(&current) {
            Ok(target) => {
                if target.is_absolute() {
                    current = target;
                } else if let Some(parent) = current.parent() {
                    current = parent.join(target);
                } else {
                    current = target;
                }
            }
            Err(_) => break,
        }
    }
    current
}

#[cfg(unix)]
fn lock_user_config(path: &Path) -> Result<fs::File, ConfigLoadError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| ConfigLoadError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ConfigLoadError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "config path has no file name"),
        })?;
    let lock_path = path.with_file_name(format!("{name}.lock"));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|source| ConfigLoadError::Io {
            path: lock_path.clone(),
            source,
        })?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(ConfigLoadError::Io {
            path: lock_path,
            source: io::Error::last_os_error(),
        });
    }
    let _ = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
    Ok(file)
}

fn patch_user_ui_value(path: &Path, key: &str, value: toml::Value) -> Result<(), ConfigLoadError> {
    let target = resolve_config_target(path);
    #[cfg(unix)]
    let _lock_guard = lock_user_config(&target)?;

    let mut table: toml::map::Map<String, toml::Value> = match fs::read_to_string(&target) {
        Ok(s) if !s.trim().is_empty() => {
            toml::from_str(&s).map_err(|e| ConfigLoadError::Parse(e.to_string()))?
        }
        Ok(_) => toml::map::Map::new(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml::map::Map::new(),
        Err(e) => {
            return Err(ConfigLoadError::Io {
                path: target,
                source: e,
            })
        }
    };
    let ui = table
        .entry("ui".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let ui_table = ui
        .as_table_mut()
        .ok_or_else(|| ConfigLoadError::Parse("[ui] is not a table".into()))?;
    ui_table.insert(key.into(), value);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| ConfigLoadError::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    let serialized = toml::to_string(&toml::Value::Table(table))
        .map_err(|e| ConfigLoadError::Parse(format!("serialize config: {e}")))?;
    atomic_write(&target, serialized.as_bytes()).map_err(|e| ConfigLoadError::Io {
        path: target,
        source: e,
    })?;
    Ok(())
}

fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    static NEXT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "config path has no file name")
    })?;
    let mut created: Option<(PathBuf, fs::File)> = None;
    for _ in 0..16 {
        let seq = NEXT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!(
            ".{}.{}.{}.{}.tmp",
            name.to_string_lossy(),
            std::process::id(),
            unique,
            seq
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (tmp, mut file) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate temp config file",
        )
    })?;
    let write_res = (move || -> io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn replace_file(tmp: &Path, dest: &Path) -> io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(_err) if dest.exists() => {
            fs::remove_file(dest)?;
            fs::rename(tmp, dest)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{OutputScript, PunctWidth};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_paths() -> (ProfilePaths, PathBuf) {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("auri-config-ctx-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("system.toml"),
        };
        (paths, root)
    }

    #[test]
    fn missing_files_use_defaults_and_fill_userdict() {
        let (paths, root) = temp_paths();
        let ctx = ConfigContext::open_with(paths.clone());
        assert_eq!(ctx.core_config().beam_width, 64);
        assert_eq!(
            ctx.core_config().user_dict_path.as_deref(),
            Some(paths.userdict_dir.to_string_lossy().as_ref())
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn user_overlay_partial_and_reload_if_changed() {
        let (paths, root) = temp_paths();
        let mut ctx = ConfigContext::open_with(paths.clone());
        assert!(!ctx.reload_if_changed().unwrap());

        fs::write(
            &paths.config_file,
            r#"
[ui]
punct_width = 1
output_script = 1
[core]
beam_width = 128
"#,
        )
        .unwrap();
        assert!(ctx.reload_if_changed().unwrap());
        assert_eq!(ctx.core_config().beam_width, 128);
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Full);
        assert_eq!(
            ctx.core_config().output.output_script,
            OutputScript::Traditional
        );
        assert!(!ctx.reload_if_changed().unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn system_then_user_overlay() {
        let (paths, root) = temp_paths();
        fs::write(
            &paths.system_template,
            r#"
[core]
beam_width = 64
[ui]
punct_width = 1
"#,
        )
        .unwrap();
        fs::write(
            &paths.config_file,
            r#"
[core]
beam_width = 32
"#,
        )
        .unwrap();
        let ctx = ConfigContext::open_with(paths);
        assert_eq!(ctx.core_config().beam_width, 32);
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Full);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_reload_keeps_last_known() {
        let (paths, root) = temp_paths();
        fs::write(&paths.config_file, "[ui]\npunct_width = 1\n").unwrap();
        let mut ctx = ConfigContext::open_with(paths.clone());
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Full);
        fs::write(&paths.config_file, "not = [valid").unwrap();
        assert!(ctx.reload().is_err());
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Full);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn invalid_beam_width_is_validate_error() {
        let (paths, root) = temp_paths();
        fs::write(&paths.config_file, "[core]\nbeam_width = 0\n").unwrap();
        let mut ctx = ConfigContext::open_with(paths);
        // open_with falls back to defaults on first-load failure
        assert_eq!(ctx.core_config().beam_width, 64);
        assert!(matches!(ctx.reload(), Err(ConfigLoadError::Validate(_))));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discover_default_is_home_config_auritype() {
        let paths = ProfilePaths {
            config_file: xdg_config_home()
                .join(APP_DIR_NAME)
                .join(USER_CONFIG_FILE_NAME),
            userdict_dir: xdg_data_home().join(APP_DIR_NAME).join("userdict"),
            segment_habit_dir: xdg_data_home().join(APP_DIR_NAME).join("segment_habit"),
            input_history_dir: xdg_data_home().join(APP_DIR_NAME).join("input_history"),
            system_template: PathBuf::from(DEFAULT_SYSTEM_CONFIG),
        };
        assert!(paths
            .config_file
            .ends_with(Path::new("auritype").join("config.toml")));
        assert!(paths
            .userdict_dir
            .ends_with(Path::new("auritype").join("userdict")));
    }

    #[test]
    fn persist_punct_width_updates_overlay_and_last_known() {
        let (paths, root) = temp_paths();
        fs::write(
            &paths.config_file,
            "[ui]\npunct_width = 0\n[core]\nbeam_width = 128\n",
        )
        .unwrap();
        let mut ctx = ConfigContext::open_with(paths.clone());
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Half);
        ctx.persist_punct_width(PunctWidth::Full).unwrap();
        assert_eq!(ctx.core_config().output.punct_width, PunctWidth::Full);
        assert_eq!(ctx.core_config().beam_width, 128);
        let text = fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("punct_width = 1"), "{text}");
        let reloaded = ConfigContext::open_with(paths);
        assert_eq!(reloaded.core_config().output.punct_width, PunctWidth::Full);
        assert_eq!(reloaded.core_config().beam_width, 128);
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn persist_output_script_updates_overlay_and_last_known() {
        let (paths, root) = temp_paths();
        fs::write(&paths.config_file, "[core]\nbeam_width = 128\n").unwrap();
        let mut ctx = ConfigContext::open_with(paths.clone());
        assert_eq!(
            ctx.core_config().output.output_script,
            OutputScript::Simplified
        );
        ctx.persist_output_script(OutputScript::Traditional)
            .unwrap();
        assert_eq!(
            ctx.core_config().output.output_script,
            OutputScript::Traditional
        );
        let text = fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("output_script"), "{text}");
        let reloaded = ConfigContext::open_with(paths);
        assert_eq!(
            reloaded.core_config().output.output_script,
            OutputScript::Traditional
        );
        assert_eq!(reloaded.core_config().beam_width, 128);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn persist_init_chinese_updates_overlay_and_last_known() {
        let (paths, root) = temp_paths();
        fs::write(&paths.config_file, "[core]\nbeam_width = 128\n").unwrap();
        let mut ctx = ConfigContext::open_with(paths.clone());
        assert!(ctx.core_config().init_chinese);
        ctx.persist_init_chinese(false).unwrap();
        assert!(!ctx.core_config().init_chinese);
        let text = fs::read_to_string(&paths.config_file).unwrap();
        assert!(
            text.contains("init_chinese") && text.contains("false"),
            "{text}"
        );
        let reloaded = ConfigContext::open_with(paths);
        assert!(!reloaded.core_config().init_chinese);
        assert_eq!(reloaded.core_config().beam_width, 128);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn persist_ui_value_creates_private_lock_and_waits_for_flock() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::{Duration, Instant};

        let (paths, root) = temp_paths();
        fs::write(&paths.config_file, "[ui]\npunct_width = 0\n").unwrap();
        let lock_path = paths.config_file.with_file_name("config.toml.lock");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) },
            0
        );

        let barrier = Arc::new(Barrier::new(2));
        let b2 = Arc::clone(&barrier);
        let paths_clone = paths.clone();
        let handle = thread::spawn(move || {
            let mut ctx = ConfigContext::open_with(paths_clone);
            b2.wait();
            let start = Instant::now();
            ctx.persist_punct_width(PunctWidth::Full).unwrap();
            start.elapsed()
        });

        barrier.wait();
        thread::sleep(Duration::from_millis(60));
        // 释放锁前写入另一字段，验证持锁释放后 Rust 再重读并合并，不丢字段。
        fs::write(
            &paths.config_file,
            "[pinyin]\ncorrection_enabled = true\n[ui]\npunct_width = 0\n",
        )
        .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) },
            0
        );
        drop(lock_file);

        let elapsed = handle.join().unwrap();
        assert!(elapsed >= Duration::from_millis(45), "elapsed={elapsed:?}");
        let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let final_text = fs::read_to_string(&paths.config_file).unwrap();
        assert!(
            final_text.contains("correction_enabled = true"),
            "{final_text}"
        );
        assert!(final_text.contains("punct_width = 1"), "{final_text}");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn persist_ui_value_enforces_0600_mode_and_preserves_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let (mut paths, root) = temp_paths();
        let dotfiles_dir = root.join("dotfiles");
        fs::create_dir_all(&dotfiles_dir).unwrap();
        let real_cfg = dotfiles_dir.join("real_config.toml");
        fs::write(&real_cfg, "[core]\nbeam_width = 96\n").unwrap();
        // 故意先设为 0644，验证原子替换后收紧为 0600 且不破坏外层软链
        fs::set_permissions(&real_cfg, fs::Permissions::from_mode(0o644)).unwrap();

        let link_cfg = root.join("symlink_config.toml");
        symlink("dotfiles/real_config.toml", &link_cfg).unwrap();
        paths.config_file = link_cfg.clone();

        let mut ctx = ConfigContext::open_with(paths);
        ctx.persist_output_script(OutputScript::Traditional)
            .unwrap();

        assert!(
            fs::symlink_metadata(&link_cfg)
                .unwrap()
                .file_type()
                .is_symlink(),
            "dotfiles symlink must not be clobbered by atomic_write"
        );
        let real_meta = fs::symlink_metadata(&real_cfg).unwrap();
        assert_eq!(real_meta.permissions().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&real_cfg).unwrap();
        assert!(text.contains("beam_width = 96"), "{text}");
        assert!(text.contains("output_script = 1"), "{text}");
        let _ = fs::remove_dir_all(root);
    }
}
