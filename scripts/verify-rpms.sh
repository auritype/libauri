#!/usr/bin/env bash
# Verify libauri RPM packages: payload layout and zero cross-package overlap.
#
# Usage: bash scripts/verify-rpms.sh [rpms_dir, default <repo>/dist/rpms]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RPM_DIR="${1:-${ROOT}/dist/rpms}"

die() { echo "FAIL: $*" >&2; exit 1; }
ok()  { echo "  OK: $*"; }
[ -d "${RPM_DIR}" ] || die "directory not found: ${RPM_DIR}"
RPM_DIR="$(cd "${RPM_DIR}" && pwd)"

if ! command -v rpm >/dev/null 2>&1 || ! command -v rpm2cpio >/dev/null 2>&1; then
  command -v docker >/dev/null 2>&1 || die "need rpm/rpm2cpio or docker"
  BASE_IMAGE="${RPM_BASE_IMAGE:-fedora:42}"
  exec docker run --rm \
    -v "${ROOT}:/src:ro" \
    -v "${RPM_DIR}:/rpms:ro" \
    "${BASE_IMAGE}" \
    bash -euo pipefail -c '
      dnf install -y --setopt=install_weak_deps=False rpm python3 >/dev/null 2>&1
      bash /src/scripts/verify-rpms.sh /rpms
    '
fi

shopt -s nullglob
all_rpms=("${RPM_DIR}"/*.rpm)
shopt -u nullglob
[ "${#all_rpms[@]}" -gt 0 ] || die "no .rpm files in ${RPM_DIR}"

# Drop debuginfo/debugsource/source packages from the main set.
main_rpms=()
for f in "${all_rpms[@]}"; do
  case "$(basename "${f}")" in
    *-debuginfo-*|*-debugsource-*|*.src.rpm) continue ;;
    *) main_rpms+=("${f}") ;;
  esac
done

one_rpm() {
  local pattern="$1" label="$2"
  local -a found=()
  local f
  for f in "${main_rpms[@]}"; do
    # shellcheck disable=SC2254 # ${pattern} is an intentional glob
    case "$(basename "${f}")" in
      ${pattern}) found+=("${f}") ;;
    esac
  done
  [ "${#found[@]}" -eq 1 ] || die "expected 1 ${label} (${pattern}), found ${#found[@]}"
  printf '%s\n' "${found[0]}"
}

LIB_RPM="$(one_rpm 'libauri1-*.rpm' 'libauri1')"
DEV_RPM="$(one_rpm 'libauri-devel-*.rpm' 'libauri-devel')"
COMMON_RPM="$(one_rpm 'libauri-common-*.noarch.rpm' 'libauri-common')"
PERS_RPM="$(one_rpm 'auritype-personalizationd-*.rpm' 'auritype-personalizationd')"

check_files() {
  local rpm_file="$1" desc="$2"
  shift 2
  local list path
  list="$(rpm -qlp "${rpm_file}")"
  for path in "$@"; do
    printf '%s\n' "${list}" | grep -Fq "${path}" \
      || die "${desc} missing ${path}"
  done
}

check_files "${LIB_RPM}" "libauri1" "/libauri.so.1"
check_files "${DEV_RPM}" "libauri-devel" "/auri.h" "auri.pc" "libauriConfig.cmake"
check_files "${COMMON_RPM}" "libauri-common" \
  "/usr/share/auritype/config/config.toml" \
  "/usr/share/auritype/emoji/emoji.bin" \
  "/usr/share/auritype/symbol/symbol.bin" \
  "/usr/share/auritype/models/channel-cost-v1.txt"
check_files "${PERS_RPM}" "auritype-personalizationd" \
  "auritype-personalizationd" "auritype-personalization.service" "auritype-personalization.socket"
ok "payload layout"

# Optional cloud-helper: present in the full spec build, absent is not fatal.
if printf '%s\n' "${main_rpms[@]}" | grep -q 'auritype-cloud-helper-'; then
  ok "auritype-cloud-helper present"
else
  echo "  WARN: auritype-cloud-helper RPM absent (optional package)"
fi

# Zero file-path overlap across main packages.
python3 - "${main_rpms[@]}" <<'PY'
import subprocess, sys

seen, conflicts = {}, []
for rpm in sys.argv[1:]:
    name = subprocess.check_output(["rpm", "-qp", "--qf", "%{NAME}", rpm], text=True).strip()
    for path in subprocess.check_output(["rpm", "-qlp", rpm], text=True).splitlines():
        path = path.strip()
        if not path or path.endswith("(config)"):
            continue
        if path in seen and seen[path] != name:
            conflicts.append((path, seen[path], name))
        else:
            seen[path] = name
if conflicts:
    for path, a, b in conflicts[:20]:
        print(f"ERROR: {path}: {a} vs {b}", file=sys.stderr)
    sys.exit(1)
print(f"  OK: zero file overlap across {len(sys.argv) - 1} packages")
PY

echo "VERIFY LIBAURI RPMS: OK"
