# Sunbird plugins

Plugins for [Sunbird](https://github.com/sunbird-tools/sunbird), mostly ports of Vencord plugins.

| Plugin | Description |
|---|---|
| [`copy-user-urls`](copy-user-urls) | Adds a menu row that copies the link to someone's profile |

## Installing

In Sunbird's settings, add `binn/sunbird-plugins` as a plugin repository, or install a
`.wasm` from a release with Install from file.

## Building

Needs the toolchain in `rust-toolchain.toml`, binaryen's `wasm-opt`, and `plugin-pack` from the
sunbird commit pinned in `Cargo.toml`:

```sh
cargo install --locked --git https://github.com/sunbird-tools/sunbird --rev <rev> plugin-pack
plugin-pack */ --out dist
```

## Releasing

Push a `v*` tag. CI builds every plugin and attaches the `.wasm` files plus an `external.json`
with each one's URL and sha256, which is what Sunbird reads from the latest release.
