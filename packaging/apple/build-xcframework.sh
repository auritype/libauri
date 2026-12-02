#!/usr/bin/env bash
# Build static XCFramework for iOS (device arm64 + simulator arm64/x86_64).
# Run on macOS with Xcode command-line tools and Rust iOS targets installed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="${1:-$(tr -d '[:space:]' < "${ROOT}/VERSION" | cut -d- -f1)}"
OUT_DIR="${OUT_DIR:-${ROOT}/dist/apple}"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT

mkdir -p "${OUT_DIR}" "${STAGE}/headers" "${STAGE}/sim"
cp -a "${ROOT}/c-abi/include/auri.h" "${STAGE}/headers/auri.h"
cp -a "${ROOT}/packaging/apple/module.modulemap" "${STAGE}/headers/module.modulemap"

cd "${ROOT}"
for target in aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios; do
  cargo rustc --release -p auri --no-default-features --locked --lib --crate-type staticlib --target "${target}"
done

lipo -create \
  "${ROOT}/target/aarch64-apple-ios-sim/release/libauri.a" \
  "${ROOT}/target/x86_64-apple-ios/release/libauri.a" \
  -output "${STAGE}/sim/libauri.a"

xcodebuild -create-xcframework \
  -library "${ROOT}/target/aarch64-apple-ios/release/libauri.a" -headers "${STAGE}/headers" \
  -library "${STAGE}/sim/libauri.a" -headers "${STAGE}/headers" \
  -output "${STAGE}/libauri.xcframework"

(cd "${STAGE}" && zip -q -r "${OUT_DIR}/libauri-${VERSION}.xcframework.zip" libauri.xcframework)
echo "Built iOS XCFramework: ${OUT_DIR}/libauri-${VERSION}.xcframework.zip"
