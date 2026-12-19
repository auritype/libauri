#!/usr/bin/env bash
# 设置包版本单一来源，并同步全部 packaging 的 changelog 首条。
#
# 同步范围：
#   - VERSION（单一来源）
#   - packaging/debian/changelog（新版本时插入新条目）
#   - packaging/rpm/*.spec 的 %changelog（条目缺失时插入，缺整节时新建）

# 用法：
#   bash scripts/set-version.sh 1.2.0-1 ["变更说明"]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NEW_VER="${1:-}"
MESSAGE="${2:-Release ${NEW_VER}.}"

if [ -z "${NEW_VER}" ]; then
  echo "用法: bash scripts/set-version.sh 1.2.0-1 [\"变更说明\"]" >&2
  exit 2
fi
[[ "${NEW_VER}" =~ ^[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$ ]] \
  || { echo "ERROR: 版本格式须为 X.Y.Z-N" >&2; exit 1; }

VERSION_FILE="${ROOT}/VERSION"
CHANGELOG="${ROOT}/packaging/debian/changelog"
MAINTAINER="$(sed -nE 's/^Maintainer:[[:space:]]*//p' "${ROOT}/packaging/debian/control" | head -1)"
[ -n "${MAINTAINER}" ] || MAINTAINER="AuriType Maintainers <dev@auritype.com>"

printf '%s\n' "${NEW_VER}" > "${VERSION_FILE}"
echo "OK  VERSION=${NEW_VER}"

cl_ver="$(sed -nE '1s/^[^()]+\(([^)]+)\).*/\1/p' "${CHANGELOG}" 2>/dev/null || true)"
if [ "${cl_ver}" = "${NEW_VER}" ]; then
  echo "OK  changelog 已是该版本（仅校验）"
  exit 0
fi

# RFC 2822 日期（debian changelog 要求）
if date_str="$(date -R 2>/dev/null)"; then
  :
else
  date_str="$(date '+%a, %d %b %Y %H:%M:%S %z')"
fi

tmp="$(mktemp)"
{
  cat <<EOF
libauri (${NEW_VER}) unstable; urgency=medium

  * ${MESSAGE}

 -- ${MAINTAINER}  ${date_str}

EOF
  cat "${CHANGELOG}"
} > "${tmp}"
mv "${tmp}" "${CHANGELOG}"
echo "OK  changelog 已插入新条目: packaging/debian/changelog"

# RPM %changelog：按 spec 的既有条目风格插入（无整节则在文件末尾新建）。
rpm_date="$(LC_ALL=C date '+%a %b %d %Y')"
shopt -s nullglob
for spec in "${ROOT}"/packaging/rpm/*.spec; do
  # 幂等：该版本条目已在 %changelog 中则跳过
  if awk -v ver="- ${NEW_VER}" '
      /^\* / && $0 ~ ver"$" { found=1 }
      END { exit(found ? 0 : 1) }' "${spec}"; then
    echo "OK  changelog 已有 ${NEW_VER} 条目: ${spec#"${ROOT}"/}"
    continue
  fi
  entry="* ${rpm_date} ${MAINTAINER} - ${NEW_VER}
- ${MESSAGE}"
  if grep -q '^%changelog' "${spec}"; then
    tmp="$(mktemp)"
    awk -v entry="${entry}" '
      /^%changelog/ && !done { print; print entry; done=1; next }
      { print }' "${spec}" > "${tmp}"
    mv "${tmp}" "${spec}"
  else
    printf '\n%%changelog\n%s\n' "${entry}" >> "${spec}"
  fi
  echo "OK  changelog 已插入新条目: ${spec#"${ROOT}"/}"
done
shopt -u nullglob

echo "提示: 请审阅各 changelog 的条目文本（Debian 长格式 / RPM 条目格式可能需细化）。"
