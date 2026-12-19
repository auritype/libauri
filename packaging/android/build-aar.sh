#!/usr/bin/env bash
# Build Android Prefab AAR + native SDK tarball for libauri.
# Requires: cargo-ndk, Android NDK (ANDROID_NDK_HOME), rust targets:
#   aarch64-linux-android, armv7-linux-androideabi, x86_64-linux-android
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="${1:-$(tr -d '[:space:]' < "${ROOT}/VERSION" | cut -d- -f1)}"
MIN_SDK="${ANDROID_MIN_SDK:-26}"
OUT_DIR="${OUT_DIR:-${ROOT}/dist/android}"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT

mkdir -p "${OUT_DIR}"
ABIS=("arm64-v8a" "armeabi-v7a" "x86_64")

cd "${ROOT}"
cargo ndk --platform "${MIN_SDK}" \
  -t arm64-v8a -t armeabi-v7a -t x86_64 \
  -o "${STAGE}/jni" \
  build --release -p auri --no-default-features --locked

# Verify Bionic unversioned SONAME and 16 KiB ELF page alignment (Android 15+ requirement).
for abi in "${ABIS[@]}"; do
  so="${STAGE}/jni/${abi}/libauri.so"
  [ -f "${so}" ] || { echo "ERROR: missing ${so}" >&2; exit 1; }
  soname="$(readelf -d "${so}" | sed -E -n 's/.*\(SONAME\)[^[]*\[([^]]+)\].*/\1/p')"
  [ "${soname}" = "libauri.so" ] || { echo "ERROR: ${abi} SONAME=${soname} (expected libauri.so)" >&2; exit 1; }
  if [ "${abi}" = "arm64-v8a" ] || [ "${abi}" = "x86_64" ]; then
    bad_align="$(readelf -lW "${so}" | awk '$1=="LOAD" {a=$NF; if (a != "0x4000" && a != "0x10000") print a}')"
    [ -z "${bad_align}" ] || { echo "ERROR: ${abi} LOAD alignment not >=16KiB: ${bad_align}" >&2; exit 1; }
  fi
done

# Assemble Android Prefab AAR layout
mkdir -p "${STAGE}/aar/jni" "${STAGE}/aar/prefab/modules/auri/include/auri"
cp -a "${STAGE}/jni/." "${STAGE}/aar/jni/"
cp -a "${ROOT}/c-abi/include/auri.h" "${STAGE}/aar/prefab/modules/auri/include/auri/auri.h"
cp -a "${ROOT}/LICENSE" "${STAGE}/aar/LICENSE"

cat > "${STAGE}/aar/AndroidManifest.xml" <<EOF
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="com.auritype.libauri">
</manifest>
EOF

cat > "${STAGE}/aar/prefab/prefab.json" <<EOF
{
  "schema_version": 2,
  "name": "libauri",
  "version": "${VERSION}",
  "dependencies": []
}
EOF

cat > "${STAGE}/aar/prefab/modules/auri/module.json" <<EOF
{
  "export_libraries": [],
  "library_name": "libauri"
}
EOF

for abi in "${ABIS[@]}"; do
  mdir="${STAGE}/aar/prefab/modules/auri/libs/android.${abi}"
  mkdir -p "${mdir}"
  cp -a "${STAGE}/jni/${abi}/libauri.so" "${mdir}/libauri.so"
  cat > "${mdir}/abi.json" <<EOF
{
  "abi": "${abi}",
  "api": ${MIN_SDK},
  "ndk": 27,
  "stl": "none",
  "static": false
}
EOF
done

(cd "${STAGE}/aar" && zip -q -r "${OUT_DIR}/libauri-android-${VERSION}.aar" .)
tar -C "${STAGE}/aar" -czf "${OUT_DIR}/libauri-android-sdk-${VERSION}.tar.gz" jni prefab LICENSE
echo "Built Android Prefab AAR: ${OUT_DIR}/libauri-android-${VERSION}.aar"
