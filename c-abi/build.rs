//! AuriType C-ABI 构建脚本 — SONAME 注入。
//!
//! 1. 从 Cargo.toml 的 `version` 字段提取 MAJOR 版本号。
//! 2. 向链接器传递 SONAME（Linux）或 install_name（macOS），确保动态库携带正确的
//!    ABI 兼容性元数据，遵循语义化版本控制（SemVer MAJOR.MINOR.PATCH）。
//! 3. 静态库（staticlib）构建不受影响；cdylib 构建时自动注入。
//!
//! 参考：
//!   - copilot-instructions §2：C-ABI 是 core 与 platforms 的唯一桥梁
//!   - ABI-IMPLEMENTATION-CONTEXT.md：SONAME 编码规范
//!   - debian/rules：从产物 ELF 的 DT_SONAME 取安装文件名（与本脚本注入值一致）

use std::env;

fn main() {
    // 当 Cargo.toml 的 version 或符号版本脚本发生变化时，强制重新运行构建脚本
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=libauri.map");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let crate_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();

    // 提取 MAJOR 版本号（SemVer：MAJOR.MINOR.PATCH）
    let major = crate_version.split('.').next().unwrap_or("0");

    let lib_name = "auri";

    match target_os.as_str() {
        // Linux: ELF SONAME + GNU version script（仅导出 auri_*，隐藏内部 Rust 符号）。
        // 格式：libauri.so.<MAJOR>
        "linux" => {
            let soname = format!("lib{}.so.{}", lib_name, major);
            println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,{}", soname);
            println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-libs,ALL");
            let map_path = std::path::Path::new(&manifest_dir).join("libauri.map");
            // GNU ld.bfd on non-x86 targets rejects combining rustc's own
            // generated anonymous version script with ours ("anonymous
            // version tag cannot be combined with other version tags");
            // rustc emits no script on x86/x86_64. On affected targets
            // rustc's script already restricts .dynsym exports to the
            // #[no_mangle] auri_* symbols, so skip ours there (only the
            // AURI_1.0 symbol-version node is lost on those arches;
            // SONAME still guards the ABI).
            let rustc_own_script =
                target_env == "gnu" && !matches!(target_arch.as_str(), "x86" | "x86_64");
            if map_path.is_file() && !rustc_own_script {
                println!(
                    "cargo:rustc-cdylib-link-arg=-Wl,--version-script,{}",
                    map_path.display()
                );
            }
        }

        // macOS: Mach-O install_name。
        // 格式：@rpath/libauri.<MAJOR>.dylib
        "macos" => {
            let install_name = format!("@rpath/lib{}.{}.dylib", lib_name, major);
            println!(
                "cargo:rustc-cdylib-link-arg=-Wl,-install_name,{}",
                install_name
            );
        }

        // Windows: MSVC/MinGW DLL 导出由 auri.h 的 AURI_API 与 #[no_mangle] 驱动，无 SONAME。
        "windows" => {}

        // Android (Bionic): APK jniLibs 仅接受无版本后缀的 libauri.so；
        // 且 Android 15+ / Google Play 强制 16 KiB ELF 页对齐。
        "android" => {
            let soname = format!("lib{}.so", lib_name);
            println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,{}", soname);
            println!("cargo:rustc-cdylib-link-arg=-Wl,-z,max-page-size=16384");
        }

        // iOS: 规范交付为静态 XCFramework（libauri.a），静态链接不触发 cdylib 链接参数。
        "ios" => {
            let install_name = format!("@rpath/lib{}.{}.dylib", lib_name, major);
            println!(
                "cargo:rustc-cdylib-link-arg=-Wl,-install_name,{}",
                install_name
            );
        }

        other => {
            println!(
                "cargo:warning=Unknown target_os '{}': no SONAME injected. \
                 May need manual linker flags for ABI compatibility metadata.",
                other
            );
        }
    }
}
