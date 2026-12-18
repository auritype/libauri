# libauri

Cross-platform C-ABI runtime library (`libauri.so.1`) for the AuriType IME ecosystem
(Linux IBus, Fcitx5, Wayland, Android, iOS, and Windows TSF).

- **License**: **BSD-3-Clause** (embedded `ferrous-opencc` S2t data under Apache-2.0).
  Static lexicons and neural rerank weights live in [`auritype/auritype-data`](https://github.com/auritype/auritype-data)
  so this repository remains 100% permissive BSD-3-Clause source code.
- **No cloud stack in `libauri`**: `libauri` links zero network, TLS, or Secret Service
  libraries (`bash scripts/check-libauri-no-cloud.sh`). Cloud features live strictly in
  the optional out-of-process `auritype-cloud-helper` sidecar.
- **C-ABI & Specs**: `c-abi/include/auri.h`, `docs/specs/contracts/platform-c-abi.md`,
  and `docs/specs/contracts/platform-semantic.md`.
- **Development & Contributing**: see [`CONTRIBUTING.md`](CONTRIBUTING.md) for
  standalone Rust workflows, side-by-side multi-repo development, and air-gapped builds.

## Quick Start

```bash
make build          # Release libauri.so + auritype-personalizationd
make check-abi      # Compile & link C11 auri.h layout/version probe
make test-fast      # Fast unit tests (no 104 MiB lexicon required)
make debs           # Build DEP-14 Debian packages (libauri1, libauri-dev, libauri-common, daemons)
make verify-debs    # Verify layout, symbol whitelist, GLIBC ceiling, no-cloud, 0700/0600 perms, pkg-config
```

## Multi-Platform SDKs (GitHub Releases)

| Platform | Artifact | Consumption |
| --- | --- | --- |
| Linux (Debian/Ubuntu/Kylin/UOS) | `libauri1`, `libauri-dev`, `libauri-common`, `auritype-personalizationd`, `auritype-cloud-helper` (`.deb`) | `pkg-config auri` / CMake `find_package(libauri)` |
| Linux (Fedora/openEuler/RHEL) | Symmetric `.rpm` set (`packaging/rpm/libauri.spec`) | `pkg-config auri` / CMake `find_package(libauri)` |
| Android (arm64-v8a / armeabi-v7a / x86_64) | `libauri-android-<ver>.aar` (Prefab AAR, 16 KiB aligned, unversioned `libauri.so`) | Gradle Prefab / `find_package(libauri REQUIRED CONFIG)` |
| iOS / macOS | `libauri-<ver>.xcframework.zip` + `Package.swift` | SwiftPM static XCFramework |
| Windows TSF (x64 / arm64) | `libauri-windows-<arch>-<ver>.zip` (`auri.dll`, `auri.dll.lib`, `auri.lib`, `libauriConfig.cmake`) | CMake / MSVC |
| Air-gapped / Distro buildroots | `libauri-<ver>-vendored.tar.xz` | 100% offline source rebuild |

## Full Lexicon Regression Gate

Large `.alx` lexicons are never committed to Git. Fetch them from `auritype/auritype-data`
(or a local/intranet mirror via `AURI_DATA_MIRROR` / the unified flat `AURI_MIRROR`
directory — see `auritype-data`'s `make export-mirror`). On a multi-repo machine,
lexicons already fetched into the sibling `auritype-data` checkout (or installed
under `/usr/share/auritype/lexicons`) are reused instead of downloaded again:

```bash
make fetch-lexicons
bash scripts/gate-lexicon.sh "$PWD/data/lexicons"
```
