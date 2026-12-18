# libauri/scripts — index

All entry points are also reachable via the top-level `Makefile`
(`make fetch-lexicons`, `make debs`, `make rpms`, `make vendored-tarball`,
`make check-version`, `make check-no-cloud`, …). Run scripts from the repo
root unless noted; each script header carries its exact usage.

## Conventions

- **Lexicon root**: bench/gate scripts accept an optional positional
  lexicon-root argument, else fall back to `AURI_LEXICON_ROOT`, else to the
  repo default (`data/lexicons`) or an explicit error — see each header.
- **Build dir**: everything shares the cargo-default `./target`
  (`make build`, manual `cargo build`, and IDE/rust-analyzer agree).
- **Lint**: CI runs `shellcheck -S error scripts/*.sh`. Warning-level is
  clean except `SC2337` (grep -q in pipefail pipelines in the verify
  scripts, where short inputs make the SIGPIPE race benign); keep it that
  way when adding scripts.

## Fetch & version

| Script | Purpose |
|---|---|
| `fetch-lexicons.sh` | Download lexicons into `data/lexicons/` (mirror-aware, shared SHA-256 cache, sibling/system reuse) |
| `check-version.sh` | `VERSION` ↔ debian changelog, plus sibling `auritype-data` lexicon-tag cross-check when present |

## Build & package

| Script | Purpose |
|---|---|
| `build-debs.sh` / `verify-debs.sh` | DEP-14 staged `.deb` build / verification gates |
| `build-rpms.sh` / `verify-rpms.sh` | RPM build (host `rpmbuild` or Docker) / verification |
| `make-vendored-tarball.sh` | Offline vendored source tarballs for OBS/Koji/sbuild |

## Gates

| Script | Purpose |
|---|---|
| `check-libauri-no-cloud.sh` | ADR-0019: no cloud/network/secret-service deps in libauri |
| `gate-lexicon.sh` | Full AURILEX release gate on a lexicon root (SHA-256, audit) |
| `gate-channel-cost.sh` | Channel-cost holdout gate; real-lexicon section needs `AURI_LEXICON_ROOT` (`AURI_REQUIRE_LEXICON=1` makes it mandatory) |
| `gate-v8-cold-rss.sh` | V8 production lexicon cold-start RSS budget gate |
| `gate-userdict-perms.sh` | User-data perms gate: dirs 0700 / files 0600 in the built library |
| `gate-release.sh` | P5-C release gate: correctness suites + report |
| `run-conformance.sh` | Normative v1.0 composition semantics conformance gate |
| `acceptance-personalization.sh` | Personalization daemon multi-process/profile/restart acceptance (needs a built `auritype-personalizationd`) |

## Benchmarks (manual, not CI)

| Script | Purpose |
|---|---|
| `bench-v8-wiring-micro.sh` | V8 wiring micro-benchmarks (prefix/exact/decode) |
| `bench-short-key.sh` | Short-key character latency baseline gate |
| `bench-fuzzy-long.sh` | Full-fuzzy long-string P99 / adversarial set snapshots |
