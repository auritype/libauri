# Developing & Contributing to `libauri`

`libauri` is the BSD-3-Clause cross-platform C-ABI IME runtime library for the
AuriType ecosystem. It is developed independently with **zero Git submodules**
and **zero large binary blobs** in Git.

## Repository Topology (Sibling Layout)

| Repository | Role | License |
| --- | --- | --- |
| **`auritype/libauri`** (this repo) | Core C-ABI runtime library, `auritype-personalizationd`, optional `auritype-cloud-helper`, `libauri-common`, cross-platform `docs/specs/` | BSD-3-Clause (+ Apache-2.0 `ferrous-opencc`) |
| [`auritype/auritype-data`](https://github.com/auritype/auritype-data) | Static lexicons (`.alx` / `.alx.zst`), 4M rerank model, mirrorable `data-manifest.json` | CC-BY-4.0 / GPL-3.0 / Unlicense / `LicenseRef-AuriRerank-Model` |
| [`auritype/ibus-auritype`](https://github.com/auritype/ibus-auritype) | Linux IBus frontend & Wayland/X11 candidate panel | GPL-3.0-only |

Not a repository: the unpublished raw lexicon corpus lives in a maintainer-only
sibling directory `auritype-corpus/` (see "Regenerating Lexicons from the Raw
Corpus" in §1). No tooling clones, fetches, or publishes it — only its
provenance (per-file SHA-256) is recorded publicly in `auritype-data`.

---

## 1. Standalone `libauri` Development (Pure Rust, No IBus/GTK/X11 Required)

Prerequisites: a C toolchain + `pkg-config` (`sudo apt install build-essential pkg-config`
on Debian/Ubuntu, `sudo dnf install gcc pkgconf-pkg-config` on Fedora), Rust via
rustup (repo-root `rust-toolchain.toml` pins 1.98 and auto-installs) or a distro
rustc >= 1.98, and `python3` (used by helper scripts). `curl` + `zstd` are only
needed for `make fetch-lexicons`; `debhelper` + `dpkg-dev` for `make debs`;
Docker only for `make rpms`. Release tags are `vX.Y.Z-N` and must match
`VERSION` — see [`docs/RELEASING.md`](docs/RELEASING.md). Note `make test`
exercises the real lexicons when present (fetched or reused from a sibling
`auritype-data` checkout — see §4) and quietly skips lexicon-dependent cases
when absent; `make test-fast` is the hermetic smoke gate. Real-lexicon gates
run in CI via `.github/workflows/lexicon-gate.yml` (PR + nightly).

```bash
git clone https://github.com/auritype/libauri.git
cd libauri

# Fast unit tests (uses built-in <100 KiB synthetic fixtures; no large lexicon needed)
make test-fast

# Build release libauri.so + auritype-personalizationd and verify C11 ABI layout
make build
make check-abi

# Verify non-Unix / non-UDS portability (Android / iOS / Windows core path)
cargo check -p auri --no-default-features

# Verify ADR-0019 no-cloud stack & 0700/0600 privacy permissions
bash scripts/check-libauri-no-cloud.sh
```

### Running Full Lexicon Regression Gates

Large `.alx` lexicons are never committed to Git. Fetch them from
`auritype/auritype-data` (override via `AURI_DATA_MIRROR` for domestic mirrors
or local `file:///...` directories):

```bash
make fetch-lexicons
bash scripts/gate-lexicon.sh "$PWD/data/lexicons"
```

### Regenerating Lexicons from the Raw Corpus (Maintainers Only)

Published `.alx` artifacts are generated from raw sources that are **never
published**: they live in a private sibling directory `../auritype-corpus/`
(outside every public repo; override with `CORPUS_ROOT=` / `AURITYPE_CORPUS_SRC=`,
or pass an explicit `INPUT=`). This section is the public record of that
directory's expected layout — the data itself is never committed anywhere.

```
auritype-corpus/
├── wanxiang/dicts/*.dict.yaml          # rime-wanxiang-data subset (CC-BY-4.0)
├── wubi/
│   ├── wubi86.chars.dict.yaml          # from rime-frost (GPL-3.0-only)
│   ├── wubi86.words.dict.yaml
│   ├── wubi98.dict.yaml                # from 98wubi-tables (Unlicense)
│   └── charset/GB18030-27533.txt
└── emoji/
    ├── emoji.toml / emoji-map.txt      # → tracked data/emoji/emoji.bin + data/symbol/symbol.bin
    └── emoji.txt / symbols.yaml        # derived/legacy inputs, kept with the corpus
```

Which files are included (14 of 19 wanxiang dicts; the rest are excluded via
`EXCLUDE=`), their upstream URLs, and each file's SHA-256 + size are recorded
in `build_input` of `auritype-data/data-manifest.json`. Regenerate and compare
against the published `raw_sha256` to confirm you have the same corpus snapshot:

```bash
make lexicon-build-pinyin OUT=/tmp/lexicons   # auto-discovers ../auritype-corpus
make lexicon-build-wubi   OUT=/tmp/lexicons
# Stage into auritype-data (hashes, .alx.zst, release upload set) + validate:
make -C ../auritype-data stage-lexicons BUILD_OUT=/tmp/lexicons
```

Without access to the corpus (the normal case for public contributors and CI),
use the downloaded processed lexicons above instead — `lexicon-build-*` targets
are maintainer-only and fail with a hint when no corpus is found.

---

## 2. Full-Stack Local Development (Side-by-Side with `ibus-auritype`)

Clone the repos side by side (no submodule needed):

```bash
mkdir -p ~/projects/auritype && cd ~/projects/auritype
git clone git@github.com:auritype/libauri.git
git clone git@github.com:auritype/auritype-data.git
git clone git@github.com:auritype/ibus-auritype.git
```

Daily runtime iteration loop on a Linux desktop running `ibus-auritype`:

```bash
cd ~/projects/auritype/libauri
make test-fast
sudo make reload        # rebuilds & installs libauri.so.1 + personalizationd
ibus restart            # run from a plain terminal (not an IDE shell)
```

---

## 3. Consuming `libauri` from Other Frontends

- **Linux Fcitx5 / native Wayland (C++/CMake)**: install `libauri-dev` /
  `libauri-devel`, then use `find_package(libauri REQUIRED)` or
  `pkg_check_modules(AURI REQUIRED auri)`.
- **Android**: consume the Prefab AAR from GitHub Releases (unversioned
  `libauri.so` SONAME + 16 KiB page alignment).
- **iOS / macOS**: consume the static `XCFramework` via SwiftPM (`Package.swift`).
- **Windows TSF**: consume the MSVC SDK zip (`auri.dll`, `auri.dll.lib`,
  `auri.lib`, `auri.h`, `libauriConfig.cmake`).

---

## 4. Packaging, Mirrors & Air-Gapped Builds

```bash
make fetch              # Download real lexicons (shared ~/.cache/auritype cache) + all Cargo crates
make debs               # Build libauri1, libauri-dev, libauri-common, personalizationd, cloud-helper
make verify-debs        # Verify layout, symbol whitelist (auri_* only), GLIBC ceiling, no-cloud, perms, pkg-config
make vendored-tarball   # Produce 100% air-gapped libauri-X.Y.Z-vendored.tar.xz
```

Mirrors & cache: set `AURI_MIRROR` once — the preferred layout is one flat
directory/URL holding every asset by basename (build one with
`make -C ../auritype-data export-mirror`); the org layout
`<AURI_MIRROR>/auritype-data/releases/download/<tag>/…` is tried as a
fallback — or override `AURI_DATA_MIRROR` directly. Verified lexicon blobs
are cached by SHA-256 under `${AURI_CACHE_DIR:-~/.cache/auritype}/sha256/`
and shared with the `auritype-data` fetcher, so the same `.alx` is
downloaded only once. On a multi-repo machine `make fetch-lexicons` also
reuses (hardlinks) lexicons already fetched into the sibling
`../auritype-data/lexicons/` tree or installed under
`/usr/share/auritype/lexicons` instead of downloading a second copy
(`AURI_NO_LEXICON_REUSE=1` forces a fresh fetch), and `make test` falls back
to those locations via `AURI_LEXICON_ROOT` when `data/lexicons` is absent.

## 5. PR Checklist

- Keep `libauri` 100% **BSD-3-Clause** (plus Apache-2.0 `ferrous-opencc`); never add GPL code or cloud/TLS crates to `c-abi`.
- Export only `auri_*` symbols (`c-abi/libauri.map` + `AURI_API` in `c-abi/include/auri.h`).
- Keep Unix-only IPC behind `#[cfg(all(unix, feature = "uds-ipc"))]`.
- Never commit `.alx`, `.ttf`, or production `.safetensors` weights to Git.
