# auri-emoji-pack

Builds the compact emoji catalog consumed by `auri-capabilities`.

The maintained `emoji.toml` is **product-owned raw material** and is not
imported into this repository. This directory keeps only:

- the packer;
- the binary format shared with `crates/emoji-format`;
- [examples/emoji.toml](examples/emoji.toml), a minimal schema example.

Typical use from the libauri repo root (the maintained raw source lives in the
maintainer-only sibling corpus; `make emoji-catalog` wraps this):

```bash
cargo run -p auri-emoji-pack -- \
  --input ../auritype-corpus/emoji/emoji.toml \
  --output data/emoji/emoji.bin
```


Runtime only loads the generated `.bin`; it does not parse TOML.
