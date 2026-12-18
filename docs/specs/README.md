# Specifications

Cross-platform engine specifications owned by this repository
(`auritype/libauri`):

- **C-ABI & platform contracts**
  - [`contracts/platform-c-abi.md`](contracts/platform-c-abi.md) — C-ABI surface (`auri.h`, `libauri.map` symbol whitelist, `auri_abi_version()`)
  - [`contracts/platform-semantic.md`](contracts/platform-semantic.md) — platform-independent input semantics
- **Binary formats**
  - [`formats/emoji-catalog.md`](formats/emoji-catalog.md) — emoji catalog (`emoji.bin`)
  - [`formats/symbol-catalog.md`](formats/symbol-catalog.md) — symbol catalog (`symbol.bin`)

Frontend-specific specifications live in their own repositories, notably
the IBus candidate-panel protocol in
[`auritype/ibus-auritype`](https://github.com/auritype/ibus-auritype/tree/main/docs/specs).

> Historical design documents from the pre-split monorepo (v8 RFCs,
> architecture notes, personalization design records) were not carried
> over into this repository. Code comments citing them are historical
> traces of the design's origin, not live links.
