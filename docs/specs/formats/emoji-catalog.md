---
metadata-version: "1"
title: Emoji Catalog Binary Format v1
kind: specification
authority: normative
status: normative
owner: product
---

# Emoji Catalog Binary Format v1

| 项目 | 内容 |
| --- | --- |
| 状态 | 生效 |
| 扩展名 | `.bin` |
| magic | `AURIEMJ1` |
| version | `1` |
| 字节序 | little-endian |

用于 `deps/libauri/data/emoji/emoji.bin`。外部 `emoji.toml` 由
`deps/libauri/tools/emoji-pack` 编译；runtime 只校验/读取。schema 示例见
`deps/libauri/tools/emoji-pack/examples/emoji.toml`。

## Header (64 B)

| offset | size | field |
| --- | --- | --- |
| 0 | 8 | magic `AURIEMJ1` |
| 8 | 2 | version = 1 |
| 10 | 2 | header_size = 64 |
| 12 | 4 | entry_count |
| 16 | 4 | keyword_count |
| 20 | 4 | data_offset |
| 24 | 4 | data_len |
| 28 | 32 | source_hash（可选校验，不参与匹配） |
| 60 | 4 | reserved = 0 |

## Entry table (24 B each, at offset 64)

| offset | size | field |
| --- | --- | --- |
| 0 | 4 | emoji_start |
| 4 | 4 | emoji_len |
| 8 | 4 | description_start |
| 12 | 4 | description_len |
| 16 | 4 | keyword_start |
| 20 | 4 | keyword_count |

## Keyword table (8 B each, after entries)

| offset | size | field |
| --- | --- | --- |
| 0 | 4 | text_start |
| 4 | 2 | text_len |
| 6 | 2 | reserved = 0 |

## Data arena

UTF-8 bytes，`data_offset` 起，`data_len` 字节。相同字符串在构建时去重，span 指向同一区间。

## Validation

- 文件 ≤1 MiB；header magic/version/header_size 必须匹配。
- entry_count ≤4096；keyword_count ≤16384；arena ≤512 KiB。
- 表边界不得越过 `data_offset`；`data_offset + data_len == file_len`。
- 所有 span 在 arena 内、非空、长度符合 emoji/description/keyword 上限，且 arena 为合法 UTF-8。
- entry 的 keyword range 必须在 keyword 表内且 `keyword_count > 0`。
- 读取失败时 runtime 告警并回退内嵌目录；不得 panic。

## Matching

保持既有语义：关键词 == 词面 3 分；词面包含关键词或词面是关键词前缀 2 分。
按分数降序、源顺序稳定排序，最多返回 32 条。
