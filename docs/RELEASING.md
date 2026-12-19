# 发布 libauri

跨仓顺序：**libauri → auritype-data 数据包 → ibus-auritype**。
ibus 的 bundle 从已发布的 Release 拉上游包，上游没发完不要打 ibus tag。

## 步骤

1. `bash scripts/set-version.sh X.Y.Z-N "变更说明"`，审阅 debian/rpm changelog。
2. 确认 `main` CI 全绿（含 `rpm-smoke`）。
3. 打 annotated 或 lightweight tag `vX.Y.Z-N` 并推送。Release workflow 构建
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
