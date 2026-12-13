# Sunbird plugins

Plugins for [Sunbird](https://github.com/sunbird-tools/sunbird), mostly ports of Vencord plugins.

| Plugin | Description |
|---|---|
| [`copy-user-urls`](copy-user-urls) | Adds a menu row that copies the link to someone's profile |
| [`custom-commands`](custom-commands) | Allows you to create custom slash commands / tags |
| [`dm-history`](dm-history) | Remembers the DMs you close and lists them on a page, where you can open them again |
| [`fake-block`](fake-block) | Unfriending or blocking asks first, and can be faked on your client for 10 minutes |
| [`fake-status`](fake-status) | Shows others a different status from your real one, like Idle while you are on Do Not Disturb (desktop, needs a Sunbird build from 2026-12-11 or later) |
| [`max-calls`](max-calls) | Watches voice channels without joining and notifies you when someone joins |
| [`pin-friends`](pin-friends) | Pins friends into your own categories, on a page of their own |
| [`quick-mention`](quick-mention) | Adds a message action that mentions the message's author in the message box |
| [`recent-unreplied`](recent-unreplied) | A header button listing recent DMs you haven't replied to, with inline replies |
| [`trace-hide`](trace-hide) | Hides chosen people and servers while it is on: their DMs, pings and call rings go to an inbox instead |

`dm-history`, `fake-block`, `fake-status`, `max-calls`, `pin-friends`, `recent-unreplied` and `trace-hide` compile and lint clean but have not been run in a client yet.

## Installing

Copy a plugin's link from https://binn.github.io/sunbird-plugins/ and paste it into Install plugin
in Sunbird's settings. The links are direct, like
`https://raw.githubusercontent.com/binn/sunbird-plugins/main/publish/copy-user-urls.wasm`.

## Building

Needs the toolchain in `rust-toolchain.toml`, binaryen's `wasm-opt`, and `plugin-pack` from the
sunbird commit pinned in `Cargo.toml`:

```sh
cargo install --locked --git https://github.com/sunbird-tools/sunbird --rev <rev> plugin-pack
plugin-pack */ --out dist
```

## Publishing

`./publish.ps1` builds every plugin into `publish/` and rewrites `publish/plugins.json`, which the
links page lists. Commit and push the result to update the links.

## Releasing

Push a `v*` tag. CI builds every plugin and attaches the `.wasm` files plus an `external.json`
with each one's URL and sha256, which is what Sunbird reads from the latest release.
