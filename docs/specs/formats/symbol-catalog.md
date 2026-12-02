---
metadata-version: "1"
title: Symbol Catalog Binary Format v1
kind: specification
authority: normative
status: normative
owner: product
---

# Symbol Catalog Binary Format v1 (`AURISYM1`)

独立于 emoji 联想目录的 SymbolPad 浏览词表。

| 偏移 | 字段 | 说明 |
| --- | --- | --- |
| 0 | magic 8 | `AURISYM1` |
| 8 | version u16 | `1` |
| 10 | entry_count u32 | |
| 14 | data_offset u32 | UTF-8 arena 起点 |
| 18..64 | reserved | 0 |

每条 entry 24 字节：`id u64`（由 key FNV-1a）、`category u16`、`sort_order u32`、`surface_start u32`、`surface_len u32`。

分类（16 个主类）：1 表情 / 2 颜文字 / 3 数学 / 4 希腊 / 5 角标 / 6 特殊 / 7 箭头 / 8 制表 / 9 序号 / 10 音标 / 11 盲文 / 12 全角 / 13 半角 / 14 单位 / 15 拼音 / 16 外文。侧栏按商业输入法高频配对呈 2×8 双列排布：表情·颜文字 / 全角·半角 / 特殊·序号 / 数学·单位 / 角标·箭头 / 制表·拼音 / 希腊·外文 / 音标·盲文。

分组：`sort_order / 10000` 是分类内的二级组号（0 为不分组）。表情用图标标签（1 笑脸 … 9 旗帜）；其余 15 类用简洁中文子标签（如全角：点号/括号/符号/竖排/字数；数学：算术/关系/集合/分析/几何/数集；序号：带圈/黑圈/括点/罗马/中文/字母；外文：平假/片假/俄文/韩文/拉丁等）。组名与图标由 Bridge 持有。Bridge 按组分页，每页只含一个组。

质量门禁：合法 UTF-8；不做 NFKC；禁止 NUL/换行/PUA 码位；允许 ZWJ / Variation Selector；同分类内按 surface 精确去重且严守类目语义边界；`symbol_id` 稳定；重复 key/id 拒收。

词表由 `deps/libauri/tools/symbol-pack/import_emoji.py` 从 `curated_catalog.py` 与 `data/emoji/{emoji.toml,emoji-map.txt}` 生成 `symbols.toml`（排除非表情金钱/箭头段与独立肤色/发型修饰组件），然后：

`cargo run -p auri-symbol-pack -- --input …/symbols.toml --output deps/libauri/data/symbol/symbol.bin`

正式打包只安装已生成的 `.bin`。
