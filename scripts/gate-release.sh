#!/usr/bin/env bash
# P5-C release gate: correctness suites + ReleaseGateReport.
#
# The release-gate report is still evaluated and a red report returns non-zero.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${DEB_HOST_MULTIARCH:-$(uname -m)-linux-gnu}}"
export CARGO_HOME="${CARGO_HOME:-$PWD/target/cargo-home}"
export AURI_GATE_CONFIG="${AURI_GATE_CONFIG:-$ROOT/config/config.toml}"

echo "== cargo check -p auri =="
cargo check -p auri

echo "== kernel unit tests =="
cargo test -p kernel --lib

echo "== protocol unit tests =="
cargo test -p auri-protocol --lib

echo "== config unit tests =="
cargo test -p auri-config --lib

echo "== c-abi unit tests =="
cargo test -p auri --lib

echo "== release gate report =="
cargo run -p kernel --example release_gate_report
