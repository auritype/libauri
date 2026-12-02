# auri-emoji-pack

Builds the compact emoji catalog consumed by `auri-capabilities`.

The maintained `emoji.toml` is **product-owned raw material** and is not
imported into this repository. This directory keeps only:

- the packer;
- the binary format shared with `runtime/crates/emoji-format`;
- [examples/emoji.toml](examples/emoji.toml), a minimal schema example.

Typical use from the libauri/runtime tree:

```bash
cargo run -p auri-emoji-pack -- \
  --input /path/to/emoji.toml \
  --output data/emoji/emoji.bin
```

From the product repo:

```bash
make emoji-catalog EMOJI_SRC=/path/to/emoji.toml
make emoji-catalog-check EMOJI_SRC=/path/to/emoji.toml
```

Runtime only loads the generated `.bin`; it does not parse TOML.
