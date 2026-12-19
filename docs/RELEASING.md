# 发布 libauri

跨仓顺序：**libauri → auritype-data 数据包 → ibus-auritype**。
ibus 的 bundle 从已发布的 Release 拉上游包，上游没发完不要打 ibus tag。

## 步骤

1. `bash scripts/set-version.sh X.Y.Z-N "变更说明"`，审阅 debian/rpm changelog。
2. 确认 `main` CI 全绿（含 `rpm-smoke`）。
3. 打 annotated 或 lightweight tag `vX.Y.Z-N` 并推送。tag 必须与 `VERSION`
   完全一致，否则 Release workflow 在构建前失败。Release workflow 构建
   amd64+arm64 deb、fc42 rpm、Android AAR、iOS XCFramework、Windows SDK、
   vendored tarball，并创建 GitHub Release（含 `SHA256SUMS`）。
4. 发布失败且 **尚未产生 Release** 时：修 `main`，把 tag 移到修复提交后重推。
   已有 Release 的 tag 不要移动；发下一个修订号。
5. 通知 ibus 更新 `packaging/upstream-pins.env` 的 `LIBAURI_TAG` /
   `LIBAURI_DEB_VERSION`。

## 不要做的事

- 不要在 tag 上手工 `gh release create` 拼资产，除非 publish job 失败且
  各平台 artifact 已齐全；那种情况按 artifact 扁平化后上传，并补 `SHA256SUMS`。
- arm64 deb 依赖 GNU 非 x86 目标不传 `libauri.map`（rustc 自带版本脚本）。
  改 `c-abi/build.rs` 时两边架构都要能链上。

## 签名、SBOM 与 attestation

publish job 会为每个 Release 生成 `libauri-sbom.spdx.json`，用
`RELEASE_SIGNING_KEY` secret 对 `SHA256SUMS` 做 SSH 签名（`SHA256SUMS.sig`，
命名空间 `auritype-releases`），并为全部资产生成 build-provenance
attestation。验证方法见根目录 `SIGNING.md`。手工补发资产时同样要重签
`SHA256SUMS` 并重新上传 `.sig`。

## tag 命名（决策记录）

tag 采用 `vX.Y.Z-N`，其中 `N` 是 Debian 修订号、与 deb/rpm 版本号完全
对应。这是既定方案，不再变更：改名需要同步改跨仓 pins、fetch 脚本与
`check-version.sh`，收益为零。已发布的 tag 视为不可变。
