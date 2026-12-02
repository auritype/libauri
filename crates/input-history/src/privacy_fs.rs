//! 用户私有落盘：目录 `0700`、文件 `0600`（对齐用户词典；不做静态加密）。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
const DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const FILE_MODE: u32 = 0o600;

/// 纠正已存在路径的权限；失败不致命。
pub fn tighten(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            if meta.permissions().mode() & 0o777 != mode {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

pub fn tighten_dir(path: &Path) {
    #[cfg(unix)]
    tighten(path, DIR_MODE);
    #[cfg(not(unix))]
    let _ = path;
}

pub fn tighten_file(path: &Path) {
    #[cfg(unix)]
    tighten(path, FILE_MODE);
    #[cfg(not(unix))]
    let _ = path;
}

/// 私有目录；`create_dir_all` 不带 mode，会在 umask 002 下建出 0775。
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(DIR_MODE);
    }
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    tighten_dir(dir);
    Ok(())
}

fn user_file_opts() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE);
    }
    opts
}

/// 建文件时带 `0600`，避免 umask 窗口；写完再 tighten 一次。
pub fn write_private(path: &Path, body: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let mut f = user_file_opts()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    f.write_all(body)?;
    f.sync_all()?;
    tighten_file(path);
    Ok(())
}

/// 打开时收窄目录内既有文件（旧版本可能是 0664）。
pub fn tighten_dir_contents(dir: &Path) {
    tighten_dir(dir);
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_file() {
            tighten_file(&p);
        }
    }
}
